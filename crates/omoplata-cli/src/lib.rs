//! `omo` — the omoplata command-line interface.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

mod absorb;
mod attest;
mod changes;
mod exit;
mod git_bridge;
mod history;
mod landq;
mod publish;
mod report;
mod resolve;
mod stack;
mod stats;
pub mod sync;
mod tree_merge;
use omoplata_algebra::{
    kernel, merge3, rebase, validate_admitted, Admission, Conflict, Doc, Validated,
};
use omoplata_drivers::{Evidence, MergeInput, Verdict};
use omoplata_git::{
    export_matches_source, export_repo, fetch_local, import_repo, verify_repo, GitError,
};
use omoplata_identity::{
    extract_definitions, match_definitions, ApprovalCertificate, ChangeGraph, ChangeId, CommitId,
    Definition, MatchStatus, Phase, Submission, SubmissionId,
};
use omoplata_sem::{
    embed_definitions, embed_workspace_dir, find_duplicates, search, Embedded, Embedder,
    HashingEmbedder,
};
use omoplata_store::{EntryKind, Object, ObjectId, Repository};
use omoplata_work::stats::{FlagEvent, FlagSide};
use omoplata_work::{
    build_tree, flatten_values, land_submission_in_queue, AuthoredBase, BatchGates, LandingQueue,
    MapContext, OpKind, OpLog, QueueGates, QueuePolicy, QueueRegistry, RebaseEngine,
    RemoteRegistry, TreeFile, TreeFiles, WorkError, Workspace, WorkspaceRegistry,
};
use stats::Sides;
use tree_merge::{ConflictKind, MergedFile};

/// omoplata: a version control system with a verified merge kernel.
#[derive(Debug, Parser)]
#[command(
    name = "omo",
    version,
    about = "omoplata: a version control system with a verified merge kernel",
    long_about = "omoplata (omo) is a version control system built on a verified merge kernel \
        — no silent wrong answers. It is definition-level (it tracks durable definitions, not \
        files, across renames), bi-temporal (history is queryable in both valid and \
        transaction time), and git-interoperable (git objects round-trip through a release gate)."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a new omoplata repository.
    Init {
        /// Directory to initialize (defaults to the current directory).
        path: Option<PathBuf>,
    },
    /// Show which files each workspace changed against its base (ADR-0033).
    ///
    /// The base is what `omo land` would merge the change from: its last landing
    /// on the queue, or else the queue's merged head when the change was
    /// started. `A` is added, `M` modified, `D` deleted. Shows one workspace if
    /// `--workspace` or the current directory picks it, otherwise all of them.
    /// Records nothing in the op log.
    Status {
        /// Repository directory (defaults to the current directory).
        path: Option<PathBuf>,
        /// Show only this workspace.
        #[arg(long)]
        workspace: Option<String>,
        /// Queue whose landed state is the base (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
    },
    /// Hash a file's contents into the object store as a blob and print its id.
    #[command(alias = "hash-object")]
    Hash {
        /// File to read (use `-` for stdin).
        path: PathBuf,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Fold loose objects and packs into one compressed pack (ADR-0024, ADR-0027).
    ///
    /// Also the migration for repositories written before packs or before
    /// compressed packs existed. Prints the packs' stored and uncompressed
    /// sizes. Safe while other commands run. `--loose` does the reverse: it writes
    /// every packed object back as a loose file, for an older `omo`.
    Repack {
        /// Write packed objects back out as loose files and remove the packs.
        #[arg(long)]
        loose: bool,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Remove objects nothing in the repository names any more (ADR-0029).
    ///
    /// Every object id written in a file under `.omoplata/` (the op log and
    /// its checkpoint, submissions, queues, conflict records, the git map, …)
    /// is a root; trees are followed from there. Objects reached from no root
    /// and older than the grace period are removed and the survivors packed.
    /// The op log names every snapshot it records, so run `omo op expire`
    /// first to let old snapshots go.
    Gc {
        /// Keep unreachable objects younger than this: a number with an
        /// optional unit, `s`, `m`, `h` or `d` (seconds when bare).
        #[arg(long, default_value = "1h", value_parser = parse_grace)]
        grace: std::time::Duration,
        /// Report what would be removed without removing anything.
        #[arg(long)]
        dry_run: bool,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Print a stored object by id (blob bytes, or a tree listing).
    #[command(alias = "cat-object")]
    Cat {
        /// Object id, e.g. `sha256:abcd…`.
        id: String,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Show a workspace's changes as line diffs, or compare two files.
    ///
    /// With no files, diffs the workspace's working copy against the same base
    /// as `omo status` (ADR-0033), snapshotted or not. With two files, shows the
    /// line diff turning `base` into `target`; no repository is needed.
    Diff {
        /// The base file.
        #[arg(requires = "target", conflicts_with_all = ["workspace", "queue", "repo"])]
        base: Option<PathBuf>,
        /// The target file.
        target: Option<PathBuf>,
        /// Workspace to diff (defaults to the only one, or the one containing
        /// the current directory).
        #[arg(long)]
        workspace: Option<String>,
        /// Queue whose landed state is the base (defaults to `trunk`).
        #[arg(long)]
        queue: Option<String>,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Three-way merge `left` and `right` against their common `base`.
    ///
    /// Prints the merged document to stdout. A clean merge exits 0; a merge
    /// with conflicts renders conflict markers into the output, prints a
    /// summary to stderr, and exits with a non-zero status.
    Merge {
        /// The common base file.
        base: PathBuf,
        /// The left side.
        left: PathBuf,
        /// The right side.
        right: PathBuf,
    },
    /// Three-way merge three files with the Tier-2 driver chosen by extension.
    ///
    /// Selects the driver from the base path's extension (§4 Tier 2): `.rs`
    /// files use the Rust structural driver, everything else the line fallback.
    /// A *clean* driver result is then passed through the trusted kernel's
    /// admission gate (§3 P1 / §6 I8): the kernel admits it when the driver's
    /// merge certificate verifies or when it equals the kernel's own witnessed
    /// line merge; otherwise the kernel's own clean line merge replaces it, or
    /// the merge is downgraded to a conflict. Prints the merged output to stdout, the
    /// `<driver> merge: N conflict(s)` summary and the kernel verdict to stderr;
    /// exits 0 only if the merge is clean *and* kernel-admitted.
    ///
    /// With `--validate <cmd>`, kernel admission is treated as *provisional
    /// pending dynamic validation* (§3 P9): a clean, kernel-admitted merge is
    /// materialized to a temp file and `<cmd>` is run against it (a `{}`
    /// placeholder in `<cmd>` is replaced with the temp file path; if there is
    /// no placeholder, the path is appended as the last argument). If the
    /// validator exits zero the merge is accepted; if it exits non-zero the
    /// merge is **demoted to a Tier-3 semantic conflict** (P9/I12) rather than
    /// accepted.
    MergeFile {
        /// The common base file.
        base: PathBuf,
        /// The left side.
        left: PathBuf,
        /// The right side.
        right: PathBuf,
        /// Dynamic validator (P9): a shell command run against the merged
        /// output. `{}` is substituted with the merged file path; if absent, the
        /// path is appended. A non-zero exit demotes the merge to a semantic
        /// conflict.
        #[arg(long, value_name = "CMD")]
        validate: Option<String>,
    },
    /// List conflict values (§5.4: conflicts are first-class, queryable
    /// values) in a working file, or repo-wide in the landed queue heads.
    ///
    /// With just a `<path>`, scans that file for `<<<<<<<` / `=======` /
    /// `>>>>>>>` marker blocks and pins each to the definition containing it
    /// (Rust files; other files are scanned without definition pinning).
    ///
    /// With `--repo` or `--queue`, scans the landed state instead: every
    /// `reconciled/<queue>` head (or just `--queue`'s), materialized from the
    /// object store, so no workspace is needed. A `<path>` then filters to that
    /// tree-relative file.
    ///
    /// Prints one line per value:
    /// `[<queue>] <file> <definition> lines <a>-<b>: <l> line(s) onto | <r>
    /// line(s) mine`. Exit codes: 0 no values, 3 values present, 2 usage or
    /// runtime error (including malformed markers). `--json` prints the values
    /// as data instead.
    Conflicts {
        /// The file to scan (a working file, or with `--repo`/`--queue` a
        /// tree-relative path inside the landed heads).
        path: Option<PathBuf>,
        /// Only scan this queue's reconciled head (implies repository mode).
        #[arg(long)]
        queue: Option<String>,
        /// Print machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Repository directory (scans the landed queue heads).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Kernel admission of a three-way merge (§3 P1, §6 invariant I8).
    ///
    /// Runs the trusted kernel directly on three files: it independently diffs
    /// both sides, runs the executable commutation check, and — only if they
    /// commute — computes the merged document itself, emitting a checked
    /// commutation witness. There are exactly two outcomes ("no silent wrong
    /// answers"): an admitted merge with a witness (exit 0), or first-class
    /// conflict values (exit non-zero). No proposer is involved.
    Admit {
        /// The common base file.
        base: PathBuf,
        /// The left side.
        left: PathBuf,
        /// The right side.
        right: PathBuf,
    },
    /// Auto-rebase my change over a sibling `onto` change (§5.4, P3, I4).
    ///
    /// Replays my change (`base` → `mine`) on top of `onto` (which also derives
    /// from `base`). Independent edits replay cleanly; overlaps are carried
    /// forward as first-class **conflict values** rather than failing (§3 P3:
    /// "merges and rebases never fail and never block"). Prints the rebased
    /// document to stdout — conflicted spans rendered as
    /// `<<<<<<< mine / ======= / >>>>>>> onto` marker blocks, though the
    /// structured conflicts are the source of truth — and `rebase: clean` or
    /// `rebase: <k> conflict(s) carried` to stderr. Exits 0 if clean, else
    /// non-zero.
    Rebase {
        /// The common base file.
        base: PathBuf,
        /// My version (the change to replay).
        mine: PathBuf,
        /// The version to rebase onto (the new base).
        onto: PathBuf,
    },
    /// Auto-rebase a change through the change graph and op log (R4; §5.3,
    /// §5.4, §5.6).
    ///
    /// Stores `base`, `mine` and `onto` as blobs in the repository's object
    /// store (a commit id is the blob's object id), replays the change with the
    /// verified rebase algebra, and records the move on **both** of the design
    /// doc's time axes: a `Rebase` entry in the bi-temporal op log (transaction
    /// time) and a supersession edge in the change graph (valid time). Conflicts
    /// are carried forward as **values**, never blocking (§3 P3).
    ///
    /// Prints the rebased content to stdout — conflicted spans as
    /// `<<<<<<< mine / ======= / >>>>>>> onto` marker blocks — and to stderr the
    /// new tip commit id, `autorebase: clean` or `autorebase: <k> conflict(s)
    /// carried`, and the appended op-log entry. The op log is persisted, so
    /// `omo op log` shows the `Rebase` entry afterward. Exits 0 if clean, else
    /// non-zero. Requires an initialized repository.
    Autorebase {
        /// The common base file.
        base: PathBuf,
        /// My version (the change to replay).
        mine: PathBuf,
        /// The version to rebase onto (the advanced base).
        onto: PathBuf,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// The change id to record the rebase under (default: `change`).
        #[arg(long)]
        change: Option<String>,
    },
    /// List the Rust definitions in a source file, in source order.
    ///
    /// Prints each definition as `<kind> <path> (lines A-B)`.
    Defs {
        /// The Rust source file to extract definitions from.
        file: PathBuf,
    },
    /// Track definition identity across two versions of a Rust file.
    ///
    /// Prints the tiered-matcher report (§5.5): one line per matched, added,
    /// deleted, renamed, or modified definition.
    Track {
        /// The old version of the file.
        old: PathBuf,
        /// The new version of the file.
        new: PathBuf,
    },
    /// Manage workspaces: multiple working copies over one shared `.omoplata`
    /// (M2, jj-style — each workspace has its own working dir and current
    /// change, sharing the object store, op log, and refs).
    Workspace {
        #[command(subcommand)]
        action: WorkspaceCommand,
    },
    /// Snapshot a workspace's working copy and show its stack of changes (§5.9).
    ///
    /// Records the edits on disk into the change the workspace is on, and rebases
    /// the changes above it. A rebase that conflicts carries conflict values
    /// instead of stopping. Lists the stack with the top change first; `@` marks
    /// the workspace's change and the number is what `omo reorder` takes.
    Stack {
        /// Which workspace to show (defaults to current directory workspace).
        #[arg(long)]
        workspace: Option<String>,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Switch a workspace's working copy to another change and pull in the
    /// latest (§5.9).
    ///
    /// Repoints the workspace at <target> — a teammate's workspace (`ws/<name>`
    /// or just `<name>`), a change id, or a change landed on trunk — and
    /// materializes that change's current tip into the working directory, so you
    /// continue from their work. It reads the live shared op-log refs, so it also
    /// brings in everything landed since you last looked: in a shared repo there
    /// is nothing else to "pull"; across separate git repos, run
    /// `omo git fetch <path>` first to update the refs, then switch. Refuses to
    /// clobber uncommitted edits unless `--force`.
    Switch {
        /// Workspace, change, or ref to switch to (e.g. `ws/agent-2`, `agent-2`).
        target: String,
        /// Which workspace to switch (defaults to the current-directory workspace).
        #[arg(long)]
        workspace: Option<String>,
        /// Discard uncommitted edits in the working copy instead of refusing.
        #[arg(long)]
        force: bool,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Start a new change on top of the workspace's current one (§5.9).
    ///
    /// Snapshots the working copy into the current change first. The files on
    /// disk stay as they are, and edits from now on go into the new change. If
    /// the current change is not the top of its stack, the new one goes right
    /// above it. Go back to a lower change with `omo switch <change>`.
    New {
        /// The change's id (defaults to `ws/<workspace>.<n>`).
        name: Option<String>,
        /// Which workspace to operate on (defaults to the only one, or the one
        /// containing the current directory).
        #[arg(long)]
        workspace: Option<String>,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Move edits into the changes below that they belong to (§5.9).
    ///
    /// Takes the edits made since the last snapshot, or with `--all` every edit
    /// in the current change. An edit inside a Rust definition goes to the last
    /// change that touched that definition; any other goes to the change that
    /// wrote the lines around it. Edits that belong to no single change, such as
    /// new files and new definitions, stay in the current change and are listed
    /// with the reason. The files on disk do not change.
    Absorb {
        /// Only absorb into these changes.
        change: Vec<String>,
        /// Absorb every edit in the current change, not only those made since
        /// its last snapshot.
        #[arg(long)]
        all: bool,
        /// Which workspace to operate on (defaults to the only one, or the one
        /// containing the current directory).
        #[arg(long)]
        workspace: Option<String>,
        /// Queue the stack was started from (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Replay the workspace's stack onto the queue as it is now (ADR-0037).
    ///
    /// Landings, or an `omo git import` of a newer main, leave a workspace on the
    /// content it was started from. This brings the newer content in, with the
    /// workspace's own edits on top. Where the two change the same lines the
    /// change carries conflict values, shown as markers in the files, and the
    /// command exits with 3. `omo op undo` takes it back.
    Update {
        /// Which workspace to operate on (defaults to the only one, or the one
        /// containing the current directory).
        #[arg(long)]
        workspace: Option<String>,
        /// The queue to bring the stack onto.
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Swap two neighboring changes in a stack (§5.9).
    ///
    /// Swaps the changes at `index` and `index + 1`, counted from 0 at the
    /// bottom as `omo stack` numbers them. What the two do together stays the
    /// same. If they edit the same lines, the change that is now lower carries
    /// conflict values and the command exits with 3.
    Reorder {
        /// Index `i` of the change to swap with `i + 1`.
        index: usize,
        /// Which workspace to operate on (defaults to the only one, or the one
        /// containing the current directory).
        #[arg(long)]
        workspace: Option<String>,
        /// Queue the stack was started from (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Split a change in two by path (§5.9).
    ///
    /// The change keeps its edits to `paths`, and the rest move into a new change
    /// right on top of it. Splitting the change the workspace is on leaves the
    /// workspace on the new one, with the files on disk as they are.
    Split {
        /// Files or directories whose edits stay in the change.
        #[arg(required = true)]
        paths: Vec<String>,
        /// The change to split (defaults to the workspace's current one).
        #[arg(long)]
        change: Option<String>,
        /// The new change's id (defaults to `ws/<workspace>.<n>`).
        #[arg(long)]
        name: Option<String>,
        /// Which workspace to operate on (defaults to the only one, or the one
        /// containing the current directory).
        #[arg(long)]
        workspace: Option<String>,
        /// Queue the stack was started from (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Merge a change into the one below it (§5.9).
    ///
    /// The lower change keeps its id and has both edits. The other is gone from
    /// the stack; `omo log <change>` still shows where it went.
    Fold {
        /// The change to fold down (defaults to the workspace's current one).
        change: Option<String>,
        /// Which workspace to operate on (defaults to the only one, or the one
        /// containing the current directory).
        #[arg(long)]
        workspace: Option<String>,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Show a workspace's stack and what landed on a queue.
    ///
    /// Lists the stack with the top change first, then the queue's landings with
    /// the newest first. Without `--workspace`, lists every workspace unless the
    /// current directory picks one. With a change, lists that change's revisions
    /// instead. Records nothing in the op log; `omo op log` has every operation.
    Log {
        /// Show this change's revisions and landings.
        change: Option<String>,
        /// Show only this workspace's stack.
        #[arg(long, conflicts_with = "change")]
        workspace: Option<String>,
        /// Queue whose landings to list (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// List at most this many landings or revisions.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Show one change: its state and the edits it makes.
    ///
    /// The edits are against the change below it in its stack, or for the bottom
    /// change against the queue as it was when the change was started. Shows the
    /// last snapshot; `omo diff` includes edits not in one yet.
    Show {
        /// The change, or `<change>@<seq>` for the revision that operation made
        /// (defaults to the workspace's current change).
        change: Option<String>,
        /// Which workspace's change to show.
        #[arg(long, conflicts_with = "change")]
        workspace: Option<String>,
        /// Queue the bottom change was started from (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Create or update a review submission referencing change IDs (§5.10).
    Submit {
        /// Unique submission identifier.
        id: String,
        /// Submission title / description.
        #[arg(short, long)]
        title: String,
        /// List of change IDs included in this submission.
        #[arg(required = true)]
        changes: Vec<String>,
        /// Author identifier.
        #[arg(long)]
        author: Option<String>,
        /// Leave the submission pending review instead of auto-approving it —
        /// required by any queue whose policy demands approval before landing.
        #[arg(long)]
        pending: bool,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Approve a pending submission (§5.10).
    Approve {
        /// Submission ID to approve.
        id: String,
        /// Reviewer identifier recorded on the approval.
        #[arg(long)]
        by: Option<String>,
        /// Sign the approval with this secret key file (ADR-0018), binding it
        /// to the submission's current content. Defaults to
        /// `$OMO_SIGNING_KEY`. Queues created with `--attested` count only
        /// signed approvals by keys the repository trusts for the reviewer.
        #[arg(long, value_name = "PATH")]
        sign_key: Option<PathBuf>,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Land an approved submission through a merge queue (§5.10, ADR-0009).
    ///
    /// The target queue's policy gates the landing: approval requirement,
    /// carried-conflict rule, and — when the queue configures a validator —
    /// P9 dynamic validation of the submission's materialized content. A
    /// refused landing mutates nothing.
    Land {
        /// Submission ID(s) to land. Several IDs form a **Tier-0 batch**
        /// (§5.10): pairwise-disjoint submissions validate as one and land in
        /// a single locked transaction; an overlapping pair refuses the whole
        /// batch with the colliding paths named.
        #[arg(required = true)]
        ids: Vec<String>,
        /// Queue to land into (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Print a machine-readable JSON report on stdout, including the
        /// carried conflict-value count of the reconciled head.
        #[arg(long)]
        json: bool,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Reconcile several submissions into one merged tree against a queue's
    /// landed base, carrying conflicts as values (ADR-0010, Phase 3).
    ///
    /// This is the git-beating move: where git rejects a non-fast-forward push,
    /// omoplata *merges*. The submissions are folded through the Tier-2
    /// structural driver against the queue's current landed state (their shared
    /// base) — changes to different definitions of one file combine cleanly;
    /// changes to the *same* definition ride through as first-class **conflict
    /// values** (§5.4) rather than refusing the reconciliation. The merged tree
    /// is written to a `reconciled/<queue>` head you can `omo switch` onto. A
    /// strict queue still refuses to keep carried values; a permissive one keeps
    /// them for later resolution. Exit 0 clean, 3 if it carries conflict
    /// values, 2 on error.
    Reconcile {
        /// Submission ID(s) to reconcile against the queue base.
        #[arg(required = true)]
        ids: Vec<String>,
        /// Queue whose landed state is the shared base (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Print a machine-readable JSON report on stdout.
        #[arg(long)]
        json: bool,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Land an already-landed submission into a second queue, carrying its
    /// approval forward with a certificate (ADR-0009 backports, I5).
    ///
    /// Two certificates are admitted. **Identity**: the change's tip is
    /// byte-identical to the tip reviewed in the source queue. **Commutation**:
    /// the change moved (rebased past intervening landings), but every changed
    /// definition matches the source queue's landed history and none the review
    /// approved was altered — so the approval commutes to what lands. A move
    /// that invents an unreviewed definition refuses with a re-review demand
    /// naming it. The target queue's own gates still apply.
    Backport {
        /// Submission ID to backport.
        id: String,
        /// Target queue.
        #[arg(long)]
        to: String,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Resolve carried conflict values in a queue's landed state (§5.4,
    /// ADR-0011).
    ///
    /// `list` enumerates every carried value repo-wide; `show` prints the
    /// base, onto (landed mainline) and mine (incoming change) versions of one
    /// value; `apply` replaces it with a chosen side or an edit, records a
    /// `resolve` operation, lands the result through the queue, and verifies
    /// from a fresh materialization that the value is gone.
    Resolve {
        #[command(subcommand)]
        action: resolve::ResolveCommand,
    },
    /// Generate and inspect reviewer signing keys (ADR-0018).
    Key {
        #[command(subcommand)]
        action: attest::KeyCommand,
    },
    /// Manage the reviewer keys this repository trusts for attested
    /// approval (ADR-0018).
    Reviewer {
        #[command(subcommand)]
        action: attest::ReviewerCommand,
    },
    /// Manage named landing queues and their policies (ADR-0009).
    Queue {
        #[command(subcommand)]
        action: QueueCommand,
    },

    /// Manage remotes: other omoplata repos this one can fetch from (ADR-0010).
    Remote {
        #[command(subcommand)]
        action: RemoteCommand,
    },
    /// Replicate a remote's landed state into local remote-tracking refs
    /// (ADR-0010, Phase 1).
    ///
    /// Copies the object closure of each of the remote's `public/*` refs into
    /// this store and records them under `remotes/<name>/…` via the op log, so
    /// `omo switch <name>/<change>` (or `remotes/<name>/…`) drops your workspace
    /// onto a teammate's remote-landed work. Reads only — landing stays local.
    /// Because the repo is content-addressed, a re-fetch copies only what is
    /// new. Private `ws/*` refs are not fetched; land to share.
    Fetch {
        /// The remote to fetch from: a registered name, or a path to a repo.
        remote: String,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Land a local submission on a remote through *its* landing policy
    /// (ADR-0010, Phase 2 — the remote is the landing authority).
    ///
    /// Replicates the submission's change content into the remote store, records
    /// the submission (its approval + certificates travel with it), then runs
    /// the remote's queue policy against the remote's landed state — approval,
    /// carried-conflict rule, P9 validation, and definition-granular batch
    /// disjointness — and lands it under the remote's lock, or refuses with the
    /// reason. The remote re-validates content against its own trunk; it does
    /// not trust the client to have done so.
    Push {
        /// The remote to push to: a registered name, a path, an http:// URL of
        /// an `omo serve` daemon, or an https:// URL of a hosting forge.
        remote: String,
        /// The submission id to land on the remote.
        id: String,
        /// Target queue on the remote (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Put the submission in the remote's landing queue for its runner
        /// (`omo queue run` there) instead of landing it now (ADR-0026). The
        /// remote checks approval at once; its runner applies the rest of the
        /// queue's gates when it reaches the entry. Watch it with
        /// `omo queue pending --remote <remote> --history`.
        #[arg(long)]
        enqueue: bool,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Serve a repository as a networked landing authority over HTTP (ADR-0010).
    ///
    /// Exposes the repo at `--addr` so remote clients can
    /// `omo fetch http://<addr>` its landed state and
    /// `omo push http://<addr> <id>` submissions through its policy — the
    /// landing authority, now off-box. HTTP only; terminate TLS at a fronting
    /// proxy/tunnel. With `--token` (or `OMO_TOKEN`) every request must present
    /// `Authorization: Bearer <token>`; without it, the server is open (for
    /// loopback or a trusted network). Runs until interrupted.
    Serve {
        /// Address to bind, e.g. `127.0.0.1:8080` (`:0` picks a free port,
        /// printed on startup).
        #[arg(long, default_value = "127.0.0.1:0")]
        addr: String,
        /// Require this bearer token on every request. Falls back to the
        /// `OMO_TOKEN` environment variable; unset means an open server.
        #[arg(long)]
        token: Option<String>,
        /// Repository directory (defaults to current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },

    /// Inspect and update the repository's refs via the operation log (§5.6).
    Ref {
        #[command(subcommand)]
        action: RefCommand,
    },
    /// Inspect and undo entries in the bi-temporal operation log (§5.6).
    Op {
        #[command(subcommand)]
        action: OpCommand,
    },
    /// Evaluate a revset expression over the current refs (§5.8).
    ///
    /// Prints the matching commit ids, one per line. Supports `a & b`, `a | b`,
    /// `~a`, parentheses, `all()`, `heads()`, `draft()`, `public()`,
    /// `landed(<queue>)`, `queued(<queue>)` (bare forms mean `trunk`), bare
    /// ref names, and `id:<hex>` literals.
    Revset {
        /// The revset expression, e.g. `'main | feature'`.
        expr: String,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Git interoperability: the I9 round-trip gate and import (§3 P8, §6 I9).
    Git {
        #[command(subcommand)]
        action: GitCommand,
    },
    /// Detect likely duplicate work across Rust files (§5.7, §8).
    ///
    /// Extracts and embeds every definition across all the given files, then
    /// flags definition pairs whose embeddings are more similar than
    /// `--threshold` — the design's "two agents implementing the same thing"
    /// detector (conflict avoidance before textual collision). Prints each pair
    /// as `<score>  <file>:<def> ~ <file>:<def>`, or `no likely duplicate
    /// definitions` if none.
    Dup {
        /// The Rust source files to scan. If empty, automatically scans all active registered workspaces in the repository.
        files: Vec<PathBuf>,
        /// Cosine-similarity threshold in [0, 1]; pairs at or above are flagged.
        #[arg(long, default_value_t = 0.85)]
        threshold: f32,
        /// Use the real transformer model (all-MiniLM-L6-v2) instead of the
        /// deterministic hashing stand-in. Requires the binary to be built with
        /// `--features fastembed` and the model to be fetchable; otherwise a note
        /// is printed and the hashing stand-in is used. Note: the real model's
        /// similarities are lower than lexical overlap, so pass a lower
        /// `--threshold` (e.g. 0.5) with `--real-embeddings`.
        #[arg(long)]
        real_embeddings: bool,
        /// Path to the repository root (defaults to current working directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Semantic search: rank definitions by similarity to a query (§5.7).
    ///
    /// Embeds the query, extracts and embeds every definition across the given
    /// files, and prints the top-k as `<score> <file>:<def>`.
    Similar {
        /// The free-text query, e.g. `"compute area of rectangle"`.
        query: String,
        /// The Rust source files to search.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// How many results to print.
        #[arg(long, default_value_t = 5)]
        top: usize,
        /// Use the real transformer model (all-MiniLM-L6-v2) instead of the
        /// deterministic hashing stand-in. Requires the binary to be built with
        /// `--features fastembed` and the model to be fetchable; otherwise a note
        /// is printed and the hashing stand-in is used.
        #[arg(long)]
        real_embeddings: bool,
    },
    /// Measure the daily-use trial: conflicts resolved per merge tier, how many
    /// duplicate flags are correct, corruption and interop failures (ADR-0036).
    ///
    /// Other commands record what they do in `.omoplata/stats.jsonl`. This reads
    /// it, and shows how each target stands.
    Stats(stats::StatsArgs),
    /// Look for damage: read every object the repository names and check its
    /// hash, and with `--git` also check the git repository omo bridges to.
    ///
    /// Exits 1 if anything is damaged or missing. The result is recorded for
    /// `omo stats`.
    Verify {
        /// The git repository (a worktree or a git directory) to check too: every
        /// object must round-trip, and each queue's last bridged commit must hold
        /// exactly the files that landed.
        #[arg(long, value_name = "DIR")]
        git: Option<PathBuf>,
        /// Path to the repository root (defaults to current working directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
}

/// `omo git …` — git interop subcommands (§3 P8, invariant I9).
#[derive(Debug, Subcommand)]
enum GitCommand {
    /// Run the round-trip gate over every loose object in a git repository.
    ///
    /// Prints per-type object counts and `round-trip gate: PASS` (exit 0), or
    /// the failing object and `round-trip gate: FAIL` (exit non-zero).
    Verify {
        /// The repo to verify: a worktree root (`path/to/repo`) or a git
        /// directory (`path/to/repo/.git`). Auto-descends into `.git`.
        git_dir: PathBuf,
    },
    /// Import a git repository by walking its commit graph from refs.
    ///
    /// Enforces I9 (runs the gate first, refusing import if it fails), walks the
    /// commit DAG from every ref, and imports every reachable object. Prints the
    /// commit/tag/tree/blob counts and the number of git→omoplata oid mappings.
    Import {
        /// The repo to import: a worktree root (`path/to/repo`) or a git
        /// directory (`path/to/repo/.git`). Auto-descends into `.git`.
        git_dir: PathBuf,
        /// Destination omoplata repository (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// The git ref whose tip seeds omo `trunk` when trunk is empty (or
        /// fast-forwards it when trunk is still where the last import or bridge
        /// left it): `HEAD`, a branch name, a remote's branch such as
        /// `origin/main`, or a full ref name.
        #[arg(long, default_value = "HEAD")]
        trunk: String,
        /// When trunk and git have both moved since they last agreed, merge
        /// the imported tip into trunk (ADR-0014): a three-way merge over the
        /// best common ancestor, every both-sides edit through the kernel
        /// gate. The next `omo git bridge` writes it as a two-parent commit.
        /// Exits 1 and leaves trunk alone if the merge conflicts.
        #[arg(long)]
        merge: bool,
    },
    /// Print the imported commit graph, newest-first.
    ///
    /// Each line is `<short-oid> <subject>  (parents: <short-oids>)`.
    Log {
        /// The repo to read: a worktree root (`path/to/repo`) or a git
        /// directory (`path/to/repo/.git`). Auto-descends into `.git`.
        git_dir: PathBuf,
    },
    /// Exact-mode export: import a git repo, then write every object back out.
    ///
    /// Writes loose objects and refs under `<out-dir>` (a git-directory layout:
    /// `<out-dir>/objects/<xx>/…` and `<out-dir>/refs/…`), then runs the
    /// repo-level round-trip gate. Prints `exported <N> objects; round-trip vs
    /// source: PASS/FAIL` and exits non-zero on FAIL.
    Export {
        /// The repo to import and export: a worktree root (`path/to/repo`) or a
        /// git directory (`path/to/repo/.git`). Auto-descends into `.git`.
        git_dir: PathBuf,
        /// The output directory to write the reconstructed objects and refs to.
        out_dir: PathBuf,
    },
    /// Write work landed in omo into a git repository as git commits (#34).
    ///
    /// Each new state of the queue's merged head (`reconciled/<queue>`) since
    /// the last run becomes one git commit, parented on the previous bridged
    /// commit (or on the imported commit trunk was seeded from), and the git
    /// branch is fast-forwarded to it. File modes and unchanged subtrees are
    /// inherited from the parent commit. Runs are incremental; a branch that
    /// moved in git is never overwritten, and a branch checked out in a
    /// worktree is refused. Publish with `omo git push <remote> omo/trunk:main`.
    Bridge {
        /// The git repository to write into: a worktree root or a git directory.
        git_dir: PathBuf,
        /// The omo queue whose landings to bridge.
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// The git branch to write (default `omo/<queue>`).
        #[arg(long)]
        branch: Option<String>,
        /// Commit author and committer, `"Name <email>"` (default:
        /// `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL`, else `omo <omo@localhost>`).
        #[arg(long)]
        author: Option<String>,
        /// Source omoplata repository (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Write changes that have not landed as one commit on a git branch, for a
    /// pull request (ADR-0037).
    ///
    /// The commit holds the changes' edits and nothing else, on top of the git
    /// commit trunk was last imported from. Publishing again adds a commit to the
    /// branch, and merges main into it if trunk has moved. A branch never moves
    /// backwards. Refused if the branch has content that omo does not hold (run
    /// `omo git pull` first). Exits with 1 and writes nothing if the edits
    /// conflict with main (run `omo update` first).
    Publish {
        /// The git repository to write into: a worktree root or a git directory.
        git_dir: PathBuf,
        /// The changes to publish (defaults to the one the workspace is on).
        /// Changes that are on the branch already stay on it.
        changes: Vec<String>,
        /// The git branch to write.
        #[arg(long, short)]
        branch: String,
        /// The commit message (defaults to the titles the changes were
        /// submitted with, or else their names).
        #[arg(long, short)]
        message: Option<String>,
        /// Commit author and committer, `"Name <email>"` (default:
        /// `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL`, else git's `user.name` and
        /// `user.email`).
        #[arg(long)]
        author: Option<String>,
        /// Which workspace's change to publish when none is named.
        #[arg(long)]
        workspace: Option<String>,
        /// Source omoplata repository (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Merge a pull request branch into a workspace's change (ADR-0037).
    ///
    /// Brings in the commits others pushed to a branch that `omo git publish`
    /// wrote, or a whole branch that this repository has not seen. Run `git
    /// fetch` first. Exits with 3 if the change now carries conflict values.
    Pull {
        /// The git repository to read: a worktree root or a git directory.
        git_dir: PathBuf,
        /// The branch, local or on a remote.
        #[arg(long, short)]
        branch: String,
        /// Which workspace to operate on (defaults to the only one, or the one
        /// containing the current directory).
        #[arg(long)]
        workspace: Option<String>,
        /// Destination omoplata repository (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Print the omo id of an imported or bridged git object (#32).
    ///
    /// Accepts a full 40-hex git oid or a unique prefix of at least 4
    /// characters. A commit's omo id is its root tree's id. Prints
    /// `<omo-id> <kind> <git-oid>`.
    Id {
        /// The git oid or prefix.
        oid: String,
        /// The omoplata repository (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Clone objects over the git **wire protocol** (local transport, §3 P8).
    ///
    /// Speaks the real pkt-line + `upload-pack` conversation against a local
    /// `git upload-pack` process: reads the source repo's ref advertisement,
    /// negotiates a full clone (`want …`/`done`), receives the raw packfile, and
    /// imports every object into the omoplata repository through the I9 gate.
    /// Prints the advertised refs, the packfile byte count, and the imported
    /// per-type counts.
    Fetch {
        /// The source repository: a `file://` URL or a local path (a working
        /// tree or a git directory).
        repo_url: String,
        /// Destination omoplata repository (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Merge a diverged trunk with the fetched tip, as `omo git import
        /// --merge` does (ADR-0014).
        #[arg(long)]
        merge: bool,
    },
    /// Push git refs over the git **wire protocol** (local transport, ADR-0005).
    ///
    /// Speaks pkt-line + `receive-pack` to the destination repository: reads
    /// its refs, sends `<old> <new> <ref>` commands and a packfile holding only
    /// the objects it lacks, and prints git's per-ref report. Objects come from
    /// the git repository `--from` (default: the current directory), typically
    /// the one `omo git bridge` writes into, so
    /// `omo git bridge . && omo git push ../remote.git omo/trunk:main` publishes
    /// omo landings without running `git push`.
    ///
    /// A branch only fast-forwards and an existing tag never moves, unless the
    /// refspec starts with `+` or `--force` is given. Exits 1 when any ref is
    /// rejected (the remote has work you do not), 0 when all were updated or
    /// already up to date.
    Push {
        /// The destination repository: a `file://` URL or a local path (bare,
        /// a git directory, or a worktree whose checked-out branch git refuses
        /// to move).
        repo_url: String,
        /// What to push: `[+]<src>[:<dst>]`, or `:<dst>` to delete. `<src>` is
        /// a ref of the `--from` repository (`main`, `refs/tags/v1`,
        /// `omo/trunk`) or a 40-hex oid; `<dst>` defaults to `<src>`'s name.
        #[arg(required = true)]
        refspecs: Vec<String>,
        /// The git repository to push objects from (worktree root or git
        /// directory; defaults to the current directory).
        #[arg(long)]
        from: Option<PathBuf>,
        /// Force every update, as if each refspec started with `+`.
        #[arg(long, short)]
        force: bool,
    },
}

/// `omo workspace …` — workspace registry subcommands (M2).
#[derive(Debug, Subcommand)]
enum WorkspaceCommand {
    /// Register a workspace with its own working dir and a fresh current change.
    Add {
        /// The workspace name, e.g. `w1`.
        name: String,
        /// The working directory for this workspace (created if absent).
        path: PathBuf,
        /// Start the workspace from this content instead of empty: a queue name
        /// (`trunk` → its merged head `reconciled/trunk`, e.g. an imported git
        /// history), a ref (`git/heads/main`), a workspace, or a landed change.
        /// The working directory must be empty; it is filled with that tree.
        #[arg(long)]
        from: Option<String>,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// List the registered workspaces as `name  <dir>  change=<id>  tip=<commit>`.
    List {
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Remove a workspace from the registry (its op-log history is kept).
    Remove {
        /// The workspace name to remove.
        name: String,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
}

/// A queue's approval policy flags (ADR-0009, ADR-0015).
#[derive(Debug, clap::Args)]
struct ApprovalPolicyArgs {
    /// Waive the approval requirement (e.g. a sandbox queue).
    #[arg(long, conflicts_with_all = ["min_approvals", "reviewer", "exclude_author", "attested"])]
    no_approval: bool,
    /// How many distinct reviewers must approve before a submission lands.
    #[arg(long, value_name = "N", default_value_t = 1,
          value_parser = clap::value_parser!(u32).range(1..))]
    min_approvals: u32,
    /// A reviewer who must approve (repeatable); counts toward the threshold.
    #[arg(long, value_name = "NAME")]
    reviewer: Vec<String>,
    /// Do not count the submission author's own approval.
    #[arg(long)]
    exclude_author: bool,
    /// Count only attested approvals (ADR-0018): signed with
    /// `omo approve --sign-key` by a key `omo reviewer add` trusts for the
    /// reviewer, over the submission's current content.
    #[arg(long)]
    attested: bool,
}

/// `omo queue …` — named landing-queue subcommands (ADR-0009).
#[derive(Debug, Subcommand)]
enum QueueCommand {
    /// Register a landing queue with its policy.
    ///
    /// Registered queues default to the strict posture a release line wants:
    /// approval required and carried conflict values refused. The implicit
    /// `trunk` queue is the permissive opposite — the fleet keeps landing
    /// while a conflict awaits resolution (§5.4).
    Add {
        /// The queue name, e.g. `release-1.2`.
        name: String,
        /// P9 validator: a shell command run against the submission's
        /// materialized content before landing. `{}` is substituted with the
        /// content directory; without a placeholder the directory is appended.
        #[arg(long, value_name = "CMD")]
        validate: Option<String>,
        /// Allow landing content that still carries conflict values (§5.4).
        #[arg(long)]
        allow_carried: bool,
        /// Approval policy: waiver, threshold, named reviewers (ADR-0015).
        #[command(flatten)]
        approval: ApprovalPolicyArgs,
        /// Optional human description.
        #[arg(long)]
        description: Option<String>,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// List queues (including the implicit `trunk`) with their policies.
    List {
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Remove a queue from the registry (landed refs are kept — history
    /// tells the truth).
    Remove {
        /// The queue name to remove.
        name: String,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Put submissions in line to land (ADR-0020). They wait, visible to
    /// `queued()`, until `omo queue run` reaches them; the queue's gates run
    /// then, not now.
    Enqueue {
        /// Submission ID(s), landed in the order given.
        #[arg(required = true)]
        ids: Vec<String>,
        /// Queue to land into (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Withdraw a waiting submission from a queue (ADR-0020).
    Dequeue {
        /// Submission ID.
        id: String,
        /// Queue it waits in (defaults to `trunk`).
        #[arg(long, default_value = "trunk")]
        queue: String,
        /// Withdraw it from this remote's queue instead (ADR-0026): a
        /// registered name, a path, or an http(s) URL.
        #[arg(long)]
        remote: Option<String>,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// List waiting submissions in landing order (ADR-0020).
    Pending {
        /// Only this queue (defaults to every queue).
        #[arg(long)]
        queue: Option<String>,
        /// Show this remote's queue instead (ADR-0026): a registered name, a
        /// path, or an http(s) URL.
        #[arg(long)]
        remote: Option<String>,
        /// Also show what the runner recently landed or refused.
        #[arg(long)]
        history: bool,
        /// Print JSON (`{"pending": [...], "processed": [...]}`).
        #[arg(long)]
        json: bool,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Run the repository's single landing runner (ADR-0020, ADR-0008
    /// Option C): land waiting submissions oldest first, each through its
    /// queue's full policy. A refused entry is recorded and skipped.
    ///
    /// Without `--watch` it drains and exits: 0 if everything landed clean,
    /// 3 if it landed but carries conflict values, 1 if any entry was
    /// refused, 2 if another runner is active or the runner failed. With
    /// `--watch` it keeps polling until interrupted.
    Run {
        /// Only this queue (defaults to every queue).
        #[arg(long)]
        queue: Option<String>,
        /// Keep running and land new entries as they arrive.
        #[arg(long)]
        watch: bool,
        /// Poll interval for `--watch`, in milliseconds.
        #[arg(long, default_value_t = 1000, value_name = "MS")]
        interval_ms: u64,
        /// Land up to N contiguous entries of one queue in a single landing
        /// (ADR-0025). A batch the queue refuses is halved down to its head,
        /// so each entry gets the verdict it would get alone. 1 (the
        /// default) lands one entry at a time.
        #[arg(long, default_value_t = 1, value_name = "N",
              value_parser = clap::value_parser!(u16).range(1..))]
        batch: u16,
        /// Print each outcome as one JSON line.
        #[arg(long)]
        json: bool,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
}

/// `omo remote …` — remote registry subcommands (ADR-0010).
#[derive(Debug, Subcommand)]
enum RemoteCommand {
    /// Register a remote: a name bound to another omoplata repository's path.
    Add {
        /// The remote name, e.g. `origin`.
        name: String,
        /// Path to the remote repository root (the dir holding `.omoplata`),
        /// an `http://host:port` URL of an `omo serve` daemon, or an
        /// `https://host/path` URL of a forge hosting the repository (ADR-0017).
        path: PathBuf,
        /// Bearer token for an authenticated remote (an `omo serve` token or a
        /// forge access token), sent as
        /// `Authorization: Bearer <token>`. Omit for open or local remotes.
        #[arg(long)]
        token: Option<String>,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// List the registered remotes as `name  <path>`.
    List {
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Remove a remote from the registry.
    Remove {
        /// The remote name to remove.
        name: String,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
}

/// `omo ref …` — ref subcommands backed by the operation log.
#[derive(Debug, Subcommand)]
enum RefCommand {
    /// Point `name` at `commit`, appending a `SetRef` operation.
    Set {
        /// The ref name, e.g. `main`.
        name: String,
        /// The target commit id, e.g. `sha256:<hex>`.
        commit: String,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// List the current refs as `name commit`.
    List {
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
}

/// `omo op …` — operation-log subcommands.
#[derive(Debug, Subcommand)]
enum OpCommand {
    /// Print the operation log, newest first.
    Log {
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Undo the most recent step still in effect.
    ///
    /// A step is what one command recorded: undoing a landing takes back all of
    /// it. A snapshot that a stack command takes first is a step of its own, so
    /// undoing the command keeps the edits. Files follow a change whose snapshot
    /// is undone, and edits not in a snapshot are kept. Undo records new
    /// operations, so an undo can be undone.
    Undo {
        /// Go back to right after operation SEQ, undoing everything since.
        #[arg(long, value_name = "SEQ")]
        to: Option<u64>,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Fold the oldest operations into a checkpoint (ADR-0029).
    ///
    /// The refs, and the authoring base of every change still named by a
    /// ref, are kept; the folded operations can no longer be undone or
    /// listed, and as-of queries before the horizon say so. The horizon is
    /// lowered as needed so no kept undo names a folded operation, and never
    /// passes a git bridge's last exported state. Run `omo gc` afterwards to
    /// remove the snapshots nothing names any more.
    #[command(group(clap::ArgGroup::new("horizon").required(true).args(["keep", "before"])))]
    Expire {
        /// Keep the newest N operations.
        #[arg(long)]
        keep: Option<u64>,
        /// Fold every operation numbered below SEQ.
        #[arg(long)]
        before: Option<u64>,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
}

/// Parse `--grace`: a whole number with an optional `s`, `m`, `h` or `d`.
fn parse_grace(text: &str) -> Result<std::time::Duration, String> {
    let text = text.trim();
    let (digits, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => text.split_at(i),
        None => (text, "s"),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("`{text}` is not a duration like 30m, 1h or 2d"))?;
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return Err(format!("`{text}`: the unit must be s, m, h or d")),
    };
    n.checked_mul(scale)
        .map(std::time::Duration::from_secs)
        .ok_or_else(|| format!("`{text}` is too long"))
}

/// Run the `omo` command line: parse `std::env::args`, dispatch, print any
/// error, and exit the process with the command's exit code.
pub fn main() -> ! {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let code = match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            stats::record_error(&repo_arg(&matches).unwrap_or_else(|| ".".into()), &e);
            exit::ERROR
        }
    };
    // Flush buffered stdout before exiting so piped output is not lost.
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

/// The repository given to whichever subcommand `matches` ends in: its `--repo`,
/// or the positional path that `omo status` takes instead. A `path` of any other
/// command names something else, such as a file.
fn repo_arg(matches: &clap::ArgMatches) -> Option<PathBuf> {
    match matches.subcommand() {
        Some(("status", sub)) => sub.try_get_one("path").ok().flatten().cloned(),
        Some((_, sub)) => repo_arg(sub),
        None => matches.try_get_one("repo").ok().flatten().cloned(),
    }
}

/// Dispatch a command, returning the process exit code (0 = success).
fn run(cli: Cli) -> anyhow::Result<i32> {
    match cli.command {
        Command::Init { path } => cmd_init(path).map(|()| 0),
        Command::Status {
            path,
            workspace,
            queue,
        } => changes::cmd_status(path, workspace.as_deref(), &queue).map(|()| 0),
        Command::Hash { path, repo } => cmd_hash(repo, path).map(|()| 0),
        Command::Cat { id, repo } => cmd_cat(repo, id).map(|()| 0),
        Command::Repack { loose, repo } => cmd_repack(repo, loose).map(|()| 0),
        Command::Gc {
            grace,
            dry_run,
            repo,
        } => cmd_gc(repo, grace, dry_run).map(|()| 0),
        Command::Diff {
            base: Some(base),
            target: Some(target),
            ..
        } => changes::cmd_diff_files(&base, &target).map(|()| 0),
        Command::Diff {
            workspace,
            queue,
            repo,
            ..
        } => changes::cmd_diff_workspace(
            repo,
            workspace.as_deref(),
            queue.as_deref().unwrap_or(omoplata_work::TRUNK),
        )
        .map(|()| 0),
        Command::Merge { base, left, right } => cmd_merge(base, left, right),
        Command::MergeFile {
            base,
            left,
            right,
            validate,
        } => cmd_merge_file(base, left, right, validate),
        Command::Conflicts {
            path,
            queue,
            json,
            repo,
        } => resolve::cmd_conflicts(path, repo, queue.as_deref(), json),
        Command::Admit { base, left, right } => cmd_admit(base, left, right),
        Command::Rebase { base, mine, onto } => cmd_rebase(base, mine, onto),
        Command::Autorebase {
            base,
            mine,
            onto,
            repo,
            change,
        } => cmd_autorebase(repo, base, mine, onto, change),
        Command::Defs { file } => cmd_defs(file).map(|()| 0),
        Command::Track { old, new } => cmd_track(old, new).map(|()| 0),
        Command::Workspace { action } => match action {
            WorkspaceCommand::Add {
                name,
                path,
                from,
                repo,
            } => cmd_workspace_add(repo, name, path, from.as_deref()).map(|()| 0),
            WorkspaceCommand::List { repo } => cmd_workspace_list(repo).map(|()| 0),
            WorkspaceCommand::Remove { name, repo } => cmd_workspace_remove(repo, name).map(|()| 0),
        },
        Command::Stack { workspace, repo } => {
            stack::cmd_stack(repo, workspace.as_deref()).map(|()| 0)
        }
        Command::Switch {
            target,
            workspace,
            force,
            repo,
        } => cmd_switch(repo, target, workspace, force).map(|()| 0),
        Command::New {
            name,
            workspace,
            repo,
        } => stack::cmd_new(repo, name, workspace.as_deref()),
        Command::Absorb {
            change,
            all,
            workspace,
            queue,
            repo,
        } => absorb::cmd_absorb(repo, &change, all, workspace.as_deref(), &queue),
        Command::Update {
            workspace,
            queue,
            repo,
        } => stack::cmd_update(repo, workspace.as_deref(), &queue),
        Command::Reorder {
            index,
            workspace,
            queue,
            repo,
        } => stack::cmd_reorder(repo, index, workspace.as_deref(), &queue),
        Command::Split {
            paths,
            change,
            name,
            workspace,
            queue,
            repo,
        } => stack::cmd_split(
            repo,
            &paths,
            change.as_deref(),
            name,
            workspace.as_deref(),
            &queue,
        ),
        Command::Fold {
            change,
            workspace,
            repo,
        } => stack::cmd_fold(repo, change.as_deref(), workspace.as_deref()),
        Command::Log {
            change,
            workspace,
            queue,
            limit,
            repo,
        } => history::cmd_log(repo, change.as_deref(), workspace.as_deref(), &queue, limit)
            .map(|()| 0),
        Command::Show {
            change,
            workspace,
            queue,
            repo,
        } => history::cmd_show(repo, change.as_deref(), workspace.as_deref(), &queue).map(|()| 0),
        Command::Submit {
            id,
            title,
            changes,
            author,
            pending,
            repo,
        } => cmd_submit(repo, id, title, changes, author, pending).map(|()| 0),
        Command::Approve {
            id,
            by,
            sign_key,
            repo,
        } => cmd_approve(repo, id, by, sign_key).map(|()| 0),
        Command::Key { action } => attest::run_key(action),
        Command::Reviewer { action } => attest::run_reviewer(action),
        Command::Land {
            ids,
            queue,
            json,
            repo,
        } => cmd_land(repo, ids, queue, json),
        Command::Reconcile {
            ids,
            queue,
            json,
            repo,
        } => cmd_reconcile(repo, ids, queue, json),
        Command::Resolve { action } => resolve::run(action),
        Command::Backport { id, to, repo } => cmd_backport(repo, id, to).map(|()| 0),
        Command::Queue { action } => match action {
            QueueCommand::Add {
                name,
                validate,
                allow_carried,
                approval,
                description,
                repo,
            } => cmd_queue_add(repo, name, validate, allow_carried, &approval, description)
                .map(|()| 0),
            QueueCommand::List { repo } => cmd_queue_list(repo).map(|()| 0),
            QueueCommand::Remove { name, repo } => cmd_queue_remove(repo, name).map(|()| 0),
            QueueCommand::Enqueue { ids, queue, repo } => {
                landq::cmd_enqueue(repo, &ids, &queue).map(|()| 0)
            }
            QueueCommand::Dequeue {
                id,
                queue,
                remote,
                repo,
            } => landq::cmd_dequeue(repo, &id, &queue, remote.as_deref()).map(|()| 0),
            QueueCommand::Pending {
                queue,
                remote,
                history,
                json,
                repo,
            } => landq::cmd_pending(repo, queue.as_deref(), history, json, remote.as_deref())
                .map(|()| 0),
            QueueCommand::Run {
                queue,
                watch,
                interval_ms,
                batch,
                json,
                repo,
            } => landq::cmd_run(
                repo,
                &landq::RunOptions {
                    queue,
                    watch,
                    interval: std::time::Duration::from_millis(interval_ms),
                    json,
                    batch: usize::from(batch),
                },
            ),
        },
        Command::Remote { action } => match action {
            RemoteCommand::Add {
                name,
                path,
                token,
                repo,
            } => cmd_remote_add(repo, name, path, token).map(|()| 0),
            RemoteCommand::List { repo } => cmd_remote_list(repo).map(|()| 0),
            RemoteCommand::Remove { name, repo } => cmd_remote_remove(repo, name).map(|()| 0),
        },
        Command::Fetch { remote, repo } => cmd_fetch(repo, remote).map(|()| 0),
        Command::Push {
            remote,
            id,
            queue,
            enqueue,
            repo,
        } => cmd_push(repo, remote, id, queue, enqueue).map(|()| 0),
        Command::Serve { addr, token, repo } => cmd_serve(repo, addr, token).map(|()| 0),

        Command::Ref { action } => match action {
            RefCommand::Set { name, commit, repo } => cmd_ref_set(repo, name, commit).map(|()| 0),
            RefCommand::List { repo } => cmd_ref_list(repo).map(|()| 0),
        },
        Command::Op { action } => match action {
            OpCommand::Log { repo } => cmd_op_log(repo).map(|()| 0),
            OpCommand::Undo { to, repo } => history::cmd_op_undo(repo, to).map(|()| 0),
            OpCommand::Expire { keep, before, repo } => {
                cmd_op_expire(repo, keep, before).map(|()| 0)
            }
        },
        Command::Revset { expr, repo } => cmd_revset(repo, expr).map(|()| 0),
        Command::Git { action } => match action {
            GitCommand::Verify { git_dir } => cmd_git_verify(git_dir),
            GitCommand::Import {
                git_dir,
                repo,
                trunk,
                merge,
            } => cmd_git_import(git_dir, repo, &trunk, merge),
            GitCommand::Bridge {
                git_dir,
                queue,
                branch,
                author,
                repo,
            } => cmd_git_bridge(git_dir, repo, &queue, branch, author.as_deref()).map(|()| 0),
            GitCommand::Publish {
                git_dir,
                changes,
                branch,
                message,
                author,
                workspace,
                repo,
            } => publish::cmd_publish(
                repo,
                publish::Request {
                    git_dir,
                    branch,
                    changes,
                    workspace,
                    message,
                    author,
                },
            ),
            GitCommand::Pull {
                git_dir,
                branch,
                workspace,
                repo,
            } => publish::cmd_pull(repo, &git_dir, &branch, workspace.as_deref()),
            GitCommand::Id { oid, repo } => cmd_git_id(repo, &oid).map(|()| 0),
            GitCommand::Log { git_dir } => cmd_git_log(git_dir).map(|()| 0),
            GitCommand::Export { git_dir, out_dir } => cmd_git_export(git_dir, out_dir),
            GitCommand::Fetch {
                repo_url,
                repo,
                merge,
            } => cmd_git_fetch(repo_url, repo, merge),
            GitCommand::Push {
                repo_url,
                refspecs,
                from,
                force,
            } => cmd_git_push(&repo_url, &refspecs, from, force),
        },
        Command::Dup {
            files,
            threshold,
            real_embeddings,
            repo,
        } => cmd_dup(repo, files, threshold, real_embeddings).map(|()| 0),
        Command::Similar {
            query,
            files,
            top,
            real_embeddings,
        } => cmd_similar(query, files, top, real_embeddings).map(|()| 0),
        Command::Stats(args) => stats::run(args),
        Command::Verify { git, repo } => stats::cmd_verify(repo, git.as_deref()),
    }
}

/// The path to the operation log inside a repository's control directory.
pub(crate) fn oplog_path(repo: &Repository) -> PathBuf {
    OpLog::path_in(repo)
}

/// Resolve which workspace a command targets.
///
/// Uses `--workspace <name>` when given; otherwise the sole workspace if there
/// is exactly one; otherwise the workspace whose working directory contains the
/// current directory. Errors (rather than guessing) when the choice is
/// ambiguous, so a command never mutates the wrong workspace.
fn resolve_workspace<'a>(
    reg: &'a WorkspaceRegistry,
    name: Option<&str>,
) -> anyhow::Result<&'a Workspace> {
    if let Some(name) = name {
        return reg
            .get(name)
            .with_context(|| format!("no workspace named {name:?} (see `omo workspace list`)"));
    }
    if reg.workspaces().is_empty() {
        anyhow::bail!("no workspaces registered; run `omo workspace add <name> <path>`");
    }
    implied_workspace(reg)?.ok_or_else(|| {
        anyhow::anyhow!("multiple workspaces registered; pass --workspace <name> to choose one")
    })
}

/// The workspace a command means when none is named: the only one, or the one
/// whose working directory contains the current directory.
fn implied_workspace(reg: &WorkspaceRegistry) -> anyhow::Result<Option<&Workspace>> {
    if let [only] = reg.workspaces() {
        return Ok(Some(only));
    }
    let cwd = std::env::current_dir().context("determining the current directory")?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    Ok(reg.workspaces().iter().find(|w| {
        w.working_dir
            .canonicalize()
            .is_ok_and(|d| cwd.starts_with(d))
    }))
}

/// `omo workspace add <name> <path>` — register a workspace + fresh change.
///
/// The working directory is created if absent and stored canonicalized so the
/// workspace resolves from any current directory. The registry mutation runs
/// under the repository lock via [`WorkspaceRegistry::mutate_locked`].
fn cmd_workspace_add(
    repo: Option<PathBuf>,
    name: String,
    path: PathBuf,
    from: Option<&str>,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    // Resolve the starting content before registering anything, so a bad
    // `--from` leaves no half-made workspace behind.
    let start = match from {
        Some(target) => {
            let refs = OpLog::load(oplog_path(&repo))?.refs_now();
            let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?;
            let queues = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
            let tip = resolve_start_target(&refs, &reg, &queues, target).with_context(|| {
                format!("cannot start from {target:?}: no queue head, ref, workspace, or landed change by that name")
            })?;
            let oid = tip.as_str().parse::<ObjectId>().map_err(|_| {
                anyhow::anyhow!("{target} points at {tip}, which is not an object id")
            })?;
            let non_empty = std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_some());
            anyhow::ensure!(
                !non_empty,
                "{} is not empty; --from fills the working directory, so it must start empty",
                path.display()
            );
            Some((target.to_owned(), tip, oid))
        }
        None => None,
    };
    {
        // The new workspace starts its change over, which would take it out of
        // the stack another workspace has it in.
        let graph = OpLog::load(oplog_path(&repo))?.graph();
        let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?;
        let change = ChangeId::new(format!("ws/{name}"));
        stack::require_free(&reg, &graph, &change, &name)?;
    }
    std::fs::create_dir_all(&path)
        .with_context(|| format!("creating workspace directory {}", path.display()))?;
    let working_dir = path
        .canonicalize()
        .with_context(|| format!("resolving workspace directory {}", path.display()))?;
    // Read a directory that is already filled before registering it too, for the
    // same reason.
    let found = if start.is_none() {
        let mut unsaved = WorkspaceRegistry::new();
        let change = &unsaved.add(name.clone(), working_dir.clone())?.change;
        let refs = OpLog::load(oplog_path(&repo))?.refs_now();
        let tip = refs.get(change.as_str());
        Some(omoplata_work::snapshot_workspace(&repo, &working_dir, tip)?)
    } else {
        None
    };
    let change = WorkspaceRegistry::mutate_locked(&repo, |reg| {
        let ws = reg.add(name.clone(), working_dir.clone())?;
        Ok(ws.change.clone())
    })?;
    if let Some((_, _, oid)) = &start {
        omoplata_work::materialize(&repo, oid, &working_dir)?;
    }
    record_workspace_start(
        &repo,
        &name,
        &change,
        start
            .as_ref()
            .map(|(target, tip, _)| (target.as_str(), tip)),
        found.map(|tree| CommitId::new(tree.to_string())),
    )?;
    if let Some((target, ..)) = start {
        println!(
            "registered workspace {name} at {} (change {change}), started from {target}",
            working_dir.display()
        );
        return Ok(());
    }
    println!(
        "registered workspace {name} at {} (change {change})",
        working_dir.display()
    );
    Ok(())
}

/// Record what new workspace `name` starts `change` from: `(target, tip)`, or
/// the tree `found` in its directory.
///
/// A change that was worked on before is started over. The change id comes from
/// the workspace's name, so a removed workspace's name used again continues its
/// change. Without this record, everything the old directory held would look
/// deleted from the new one (ADR-0034).
///
/// A directory that already has files may be the old one, behind the queue by
/// now. Its change keeps its base, or stale files would look like edits that
/// revert other work. Only what the change held is read anew.
fn record_workspace_start(
    repo: &Repository,
    name: &str,
    change: &ChangeId,
    start: Option<(&str, &CommitId)>,
    found: Option<CommitId>,
) -> anyhow::Result<()> {
    let empty = CommitId::new(build_tree(repo, &TreeFiles::new())?.to_string());
    let message = start.map_or_else(
        || format!("start workspace {name} from its directory"),
        |(target, _)| format!("start workspace {name} from {target}"),
    );
    OpLog::mutate_locked(repo, |log| {
        let from = log.refs_now().get(change.as_str()).cloned();
        let kind = if from.is_some() || log.start_of(change.as_str()).is_some() {
            let found = found.filter(|tree| *tree != empty);
            OpKind::Switch {
                workspace: name.to_owned(),
                change: change.clone(),
                from,
                resumed: found.is_some(),
                to: found.unwrap_or_else(|| start.map_or(empty, |(_, tip)| tip.clone())),
            }
        } else if let Some((_, tip)) = start {
            OpKind::Commit {
                workspace: name.to_owned(),
                change: change.clone(),
                tree: tip.clone(),
                parent: None,
                message: Some(message.clone()),
            }
        } else {
            return Ok(());
        };
        log.append(kind, Some(message));
        Ok(())
    })?;
    Ok(())
}

/// Resolve `omo workspace add --from <target>`: a queue name names its merged
/// head (`trunk` → `reconciled/trunk`); otherwise the `omo switch` rules apply.
fn resolve_start_target(
    refs: &std::collections::BTreeMap<String, CommitId>,
    reg: &WorkspaceRegistry,
    queues: &QueueRegistry,
    target: &str,
) -> Option<CommitId> {
    if let Some(tip) = refs.get(&format!("reconciled/{target}")) {
        return Some(tip.clone());
    }
    resolve_switch_target(refs, reg, queues, target).map(|(_, tip)| tip)
}

/// `omo workspace list` — print each workspace with its dir, change, and tip.
fn cmd_workspace_list(repo: Option<PathBuf>) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?;
    let refs = OpLog::load(oplog_path(&repo))?.refs_now();
    if reg.workspaces().is_empty() {
        println!("no workspaces registered");
        return Ok(());
    }
    for ws in reg.workspaces() {
        let tip = refs
            .get(ws.change.as_str())
            .map_or_else(|| "(none)".to_owned(), ToString::to_string);
        println!(
            "{}  {}  change={}  tip={}",
            ws.name,
            ws.working_dir.display(),
            ws.change,
            tip
        );
    }
    Ok(())
}

/// `omo workspace remove <name>` — drop a workspace from the registry.
fn cmd_workspace_remove(repo: Option<PathBuf>, name: String) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    WorkspaceRegistry::mutate_locked(&repo, |reg| {
        reg.remove(&name)?;
        Ok(())
    })?;
    println!("removed workspace {name}");
    Ok(())
}

fn submission_path(repo: &Repository, id: &SubmissionId) -> PathBuf {
    repo.control_dir()
        .join("submissions")
        .join(format!("{}.json", id.as_str()))
}

fn save_submission(repo: &Repository, sub: &Submission) -> anyhow::Result<()> {
    let path = submission_path(repo, &sub.id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(sub)?;
    omoplata_store::atomic_write(&path, json.as_bytes())?;
    Ok(())
}

pub(crate) fn load_submission(repo: &Repository, id: &SubmissionId) -> anyhow::Result<Submission> {
    let path = submission_path(repo, id);
    let bytes = std::fs::read(&path).with_context(|| format!("submission {} not found", id))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| WorkError::Decode(format!("submission {id}: {e}")).into())
}

/// `omo switch <target>` — repoint a workspace at another change and
/// materialize its live tip into the working copy (§5.9).
///
/// The target resolves (via [`resolve_switch_target`]) against the shared
/// op-log refs, so the content is always the latest anyone has landed or
/// snapshotted — the "pull in what changed since I last looked" is inherent to
/// the shared repo. A dirty working copy is protected: switching would overwrite
/// un-snapshotted edits, so it refuses unless `--force`.
fn cmd_switch(
    repo: Option<PathBuf>,
    target: String,
    workspace: Option<String>,
    force: bool,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?;
    let ws = resolve_workspace(&reg, workspace.as_deref())?.clone();

    let refs = OpLog::load(oplog_path(&repo))?.refs_now();
    let queues = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
    let (change_id, tip) =
        resolve_switch_target(&refs, &reg, &queues, &target).with_context(|| {
            format!("cannot switch to {target:?}: no matching workspace, change, or landed ref")
        })?;

    let graph = OpLog::load(oplog_path(&repo))?.graph();
    stack::require_free(&reg, &graph, &change_id, &ws.name)?;

    // Never clobber un-snapshotted edits: they live only in the working copy
    // until `omo stack` records them onto the current change.
    let current_tip = refs.get(ws.change.as_str()).cloned();
    let dirty = match omoplata_work::is_dirty(&repo, &ws.working_dir, current_tip.as_ref()) {
        // `--force` discards the working copy, readable or not.
        Err(WorkError::HalfResolved { .. }) if force => true,
        state => state?.0,
    };
    if dirty && !force {
        anyhow::bail!(
            "workspace {} has uncommitted edits — snapshot them with `omo stack` (they stay on \
             change {}) or pass --force to discard and switch",
            ws.name,
            ws.change
        );
    }

    let oid = tip
        .as_str()
        .parse::<ObjectId>()
        .map_err(|_| anyhow::anyhow!("target {change_id} tip {tip} is not a valid object id"))?;
    // Ignored files (build output, local configuration) are in no snapshot, so
    // leave them on disk instead of wiping the directory (ADR-0030).
    omoplata_work::checkout(&repo, &oid, &ws.working_dir, current_tip.as_ref())?;

    // A change whose content came from a fetch or a push was in no working copy
    // here until now. Record that it is, because the next snapshot may already
    // lack files (ADR-0034).
    OpLog::mutate_locked(&repo, |log| {
        let parent = log.refs_now().get(change_id.as_str()).cloned();
        let held = log
            .start_of(change_id.as_str())
            .and_then(|(_, start)| start.held);
        if held.is_none() && parent.as_ref().is_none_or(|p| *p == tip) {
            let message = format!("check out {change_id} in workspace {}", ws.name);
            log.append(
                OpKind::Commit {
                    workspace: ws.name.clone(),
                    change: change_id.clone(),
                    tree: tip.clone(),
                    parent,
                    message: Some(message.clone()),
                },
                Some(message),
            );
        }
        Ok(())
    })?;

    let name = ws.name.clone();
    let bind = change_id.clone();
    WorkspaceRegistry::mutate_locked(&repo, move |reg| reg.set_change(&name, bind))?;

    println!(
        "switched workspace {} to change {change_id} (tip {tip})",
        ws.name
    );
    Ok(())
}

/// Resolve an `omo switch` target to `(change id, tip commit)` against the live
/// refs. Tries, first hit wins: an exact ref / change id; a registered workspace
/// name (`agent-2` → its current change); the `ws/<name>` shorthand; and a
/// change landed on trunk (`public/trunk/<name>`, or the pre-ADR-0022
/// `public/<name>`). Returns `None` if nothing matches
/// or the match has no tip yet (an empty change).
fn resolve_switch_target(
    refs: &std::collections::BTreeMap<String, CommitId>,
    reg: &WorkspaceRegistry,
    queues: &QueueRegistry,
    target: &str,
) -> Option<(ChangeId, CommitId)> {
    // Exact ref / change id (covers `ws/<name>` and a full `remotes/…` ref).
    if let Some(tip) = refs.get(target) {
        return Some((change_id_of_ref(target), tip.clone()));
    }
    // A registered workspace name → its current change.
    if let Some(ws) = reg.get(target) {
        if let Some(tip) = refs.get(ws.change.as_str()) {
            return Some((ws.change.clone(), tip.clone()));
        }
    }
    // `ws/<name>` shorthand.
    let ws_ref = format!("ws/{target}");
    if let Some(tip) = refs.get(&ws_ref) {
        return Some((ChangeId::new(ws_ref), tip.clone()));
    }
    // A change landed on the local trunk: its ADR-0022 ref, or an old-shape
    // ref only when that really is trunk's landing of `target`.
    let change = ChangeId::new(target);
    if let Some((_, tip)) = omoplata_work::find_landing(refs, omoplata_work::TRUNK, &change, |q| {
        queues.get(q).is_some()
    }) {
        return Some((change, tip.clone()));
    }
    // Remote-tracking shorthand `<remote>/<change>` (ADR-0010): e.g.
    // `origin/agent-2` or `origin/ws/agent-2` → a `remotes/origin/public/…` ref
    // (`public/trunk/…` since ADR-0022, `public/…` before it).
    if let Some((remote, rest)) = target.split_once('/') {
        for cand in [
            format!("remotes/{remote}/public/trunk/{rest}"),
            format!("remotes/{remote}/public/trunk/ws/{rest}"),
            format!("remotes/{remote}/public/{rest}"),
            format!("remotes/{remote}/public/ws/{rest}"),
            format!("remotes/{remote}/{rest}"),
        ] {
            if let Some(tip) = refs.get(&cand) {
                return Some((change_id_of_ref(&cand), tip.clone()));
            }
        }
    }
    None
}

/// The change id a ref ultimately names: strip the `remotes/<name>/` and
/// `public/` framing so switching onto a fetched or landed ref binds the
/// workspace to the underlying change (e.g. `ws/agent-2`), not the decorated
/// tracking-ref name.
fn change_id_of_ref(refname: &str) -> ChangeId {
    let mut rest = refname;
    if let Some(after_remotes) = rest.strip_prefix("remotes/") {
        // Drop the `<remote>/` segment.
        rest = after_remotes
            .split_once('/')
            .map_or(after_remotes, |(_, r)| r);
    }
    let rest = rest.strip_prefix("public/").map_or(rest, |landed| {
        landed
            .strip_prefix("trunk/")
            .filter(|c| !c.is_empty())
            .unwrap_or(landed)
    });
    ChangeId::new(rest)
}

/// Snapshot the workspaces editing the stacks of any of `changes`, so what is
/// submitted or landed is what is on disk.
///
/// A workspace that cannot be snapshotted (say, its directory is gone) keeps
/// its last recorded content, with one exception: a half-resolved conflict is
/// an error, because the last recorded content is not what its author would
/// expect to be submitting.
fn snapshot_workspaces_of<'a>(
    repo: &Repository,
    changes: impl IntoIterator<Item = &'a ChangeId>,
) -> anyhow::Result<()> {
    let changes: BTreeSet<&ChangeId> = changes.into_iter().collect();
    let blocked = stack::transact(repo, |tx| {
        let mut blocked = Vec::new();
        for ws in tx.reg.workspaces().to_vec() {
            let stack = tx.log.graph().stack_names(&ws.change);
            let named = |id: &ChangeId| changes.contains(id);
            if !named(&ws.change)
                && !named(&ChangeId::new(ws.name.clone()))
                && !stack.iter().any(named)
            {
                continue;
            }
            match stack::record(tx, &ws) {
                Ok(recorded) => blocked.extend(recorded.blocked),
                Err(e)
                    if matches!(
                        e.downcast_ref::<WorkError>(),
                        Some(WorkError::HalfResolved { .. })
                    ) =>
                {
                    return Err(e.context(format!(
                        "workspace {} holds a half-resolved conflict",
                        ws.name
                    )));
                }
                Err(_) => {}
            }
        }
        Ok(blocked)
    })?;
    for blocked in &blocked {
        stack::warn_blocked(Some(blocked));
    }
    Ok(())
}

/// `omo submit <id> --title <title> <changes...>` — create submission (§5.10).
fn cmd_submit(
    repo: Option<PathBuf>,
    id: String,
    title: String,
    changes: Vec<String>,
    author: Option<String>,
    pending: bool,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let mut change_ids: Vec<ChangeId> = changes.into_iter().map(ChangeId::new).collect();
    let author_str = author.unwrap_or_else(|| "agent".to_string());

    snapshot_workspaces_of(&repo, &change_ids)?;
    let graph = OpLog::load(oplog_path(&repo))?.graph();
    stack::require_not_folded(&graph, &change_ids)?;
    // Landing goes through a submission's changes in order, and a push sends
    // them in this one.
    stack::order_by_stack(&graph, &mut change_ids);

    let mut sub = Submission::new(
        SubmissionId::new(&id),
        title.clone(),
        change_ids,
        author_str,
    );
    let status = if pending {
        "pending approval"
    } else {
        sub.approve("auto-reviewer");
        "approved"
    };

    save_submission(&repo, &sub)?;
    println!(
        "submitted {} {:?} with {} change(s) ({status})",
        sub.id,
        sub.title,
        sub.changes.len()
    );
    Ok(())
}

/// `omo approve <id>` — record a reviewer's approval of a submission (§5.10).
///
/// Approvals accumulate (ADR-0015): each distinct reviewer is recorded once,
/// and a queue's `--min-approvals` / `--reviewer` policy counts them at land
/// time. Approving again as the same reviewer changes nothing. Runs under the
/// repository lock so concurrent approvals are never lost.
fn cmd_approve(
    repo: Option<PathBuf>,
    id: String,
    by: Option<String>,
    sign_key: Option<PathBuf>,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let key = attest::signing_key_for(sign_key)?;
    // Approvals accumulate, so load -> approve -> save is a read-modify-write:
    // hold the repository lock across it, or two concurrent reviewers each
    // save a record without the other's approval (ADR-0008).
    let _lock = repo.lock()?;
    let sub_id = SubmissionId::new(&id);
    let mut sub = load_submission(&repo, &sub_id)?;
    let reviewer = by.unwrap_or_else(|| "reviewer".to_string());
    let new = sub.approve(&reviewer);
    // Sign over the tips the submission's changes have right now: the
    // attestation covers exactly this content (ADR-0018).
    let signed = match &key {
        Some(key) => {
            let refs = OpLog::load(oplog_path(&repo))?.refs_now();
            Some((
                attest::sign(&mut sub, &reviewer, key, &refs),
                key.public_key(),
            ))
        }
        None => None,
    };
    if new || signed.as_ref().is_some_and(|(fresh, _)| *fresh) {
        save_submission(&repo, &sub)?;
    }
    let reviewers = sub.reviewers();
    println!(
        "{} {} (by {reviewer}; {} approval{}: {})",
        if new { "approved" } else { "already approved" },
        sub.id,
        reviewers.len(),
        if reviewers.len() == 1 { "" } else { "s" },
        reviewers.join(", ")
    );
    if let Some((_, public)) = signed {
        println!("attested by {reviewer} with {public}");
    }
    Ok(())
}

/// The queue approval gate as a CLI error (ADR-0015). A submission nobody
/// approved keeps the pre-ADR-0015 message; one short of the queue's threshold
/// or named reviewers says what is missing.
fn approval_gate(
    policy: &QueuePolicy,
    sub: &Submission,
    attested: &omoplata_work::AttestedReviewers,
) -> anyhow::Result<()> {
    match policy.check_approval_with(sub, attested) {
        Ok(()) => Ok(()),
        Err(omoplata_work::ApprovalShortfall::NotApproved) => anyhow::bail!(
            "submission {} is not approved (queue {})",
            sub.id,
            policy.name
        ),
        Err(shortfall) => anyhow::bail!(
            "submission {} is not approved enough for queue {}: {shortfall}",
            sub.id,
            policy.name
        ),
    }
}

/// `omo land <id> [--queue NAME]` — land a submission through a named merge
/// queue (§5.10, ADR-0009).
///
/// The queue's policy gates the landing before any state changes:
///
/// 1. **approval** — required unless the policy waives it;
/// 2. **carried conflict values** (§5.4) — the submission's content is
///    materialized from the object store and scanned; a strict queue refuses
///    content that still carries values, a permissive one lands them (and says
///    so);
/// 3. **P9 dynamic validation** — when the policy configures a validator, it
///    runs against the materialized content and only a pass lands.
///
/// The observed gate facts go to [`land_submission_in_queue`], which applies
/// policy and performs the `Draft -> Public` transition, writing
/// `public/<queue>/<change>` refs for every queue, `trunk` included (ADR-0022)
/// — the same change may therefore land in several queues (the
/// backport story) without forking its identity.
fn cmd_land(
    repo: Option<PathBuf>,
    ids: Vec<String>,
    queue: String,
    json: bool,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let report = land_core(&repo, &ids, &queue)?;
    if json {
        report::print_json(&report::LandJson::from(&report))?;
    } else {
        print_land_text(&report);
    }
    Ok(exit::OK)
}

/// What a successful landing did: the per-submission results, the reconciled
/// head it advanced, and the backport offers. Built by [`land_core`] and
/// printed as text or JSON by its callers.
pub(crate) struct LandReport {
    /// The queue landed into.
    pub(crate) queue: String,
    /// `(submission, message)` per landed submission, in order.
    pub(crate) landed: Vec<(String, String)>,
    /// The reconciliation the landing advanced `reconciled/<queue>` to.
    pub(crate) rec: Reconciliation,
    /// The P9 validation verdict, when the queue configures a validator.
    pub(crate) validated: Option<bool>,
    /// `(submission, sibling queue)` backport offers.
    pub(crate) backports: Vec<(String, String)>,
}

/// Print a [`LandReport`] in the human format: results on stdout, the
/// reconciled summary and backport offers on stderr.
fn print_land_text(report: &LandReport) {
    let rec = &report.rec;
    if let [(id, message)] = report.landed.as_slice() {
        println!("landed submission {id}: {message}");
    } else {
        println!(
            "landed {} submission(s) on queue {}, reconciled into reconciled/{} ({})",
            report.landed.len(),
            report.queue,
            report.queue,
            rec.tip
        );
        for (id, message) in &report.landed {
            println!("  landed {id}: {message}");
        }
    }
    let clean = rec.files - rec.conflicted.len();
    eprintln!(
        "reconciled/{}: {clean} file(s) merged clean, {} carrying {} conflict value(s)",
        report.queue,
        rec.conflicted.len(),
        rec.carried
    );
    report_deleted(&report.queue, rec);
    if rec.carried > 0 {
        eprintln!(
            "reconciled/{}: list them with `omo conflicts --queue {}`, resolve with `omo resolve`",
            report.queue, report.queue
        );
    }
    for (id, sibling) in &report.backports {
        eprintln!("backport available: omo backport {id} --to {sibling}");
    }
}

/// Land `ids` through `queue`: gate, reconcile, and advance the queue in one
/// locked transaction. Shared by `omo land` and `omo resolve apply`.
pub(crate) fn land_core(
    repo: &Repository,
    ids: &[String],
    queue: &str,
) -> anyhow::Result<LandReport> {
    for _ in 0..LAND_ATTEMPTS {
        if let Some(report) = try_land(repo, ids, queue)? {
            return Ok(report);
        }
    }
    anyhow::bail!(
        "the submitted changes kept moving while they were being checked; nothing landed, run \
         it again"
    )
}

/// How often [`land_core`] checks a submission again because its content moved.
const LAND_ATTEMPTS: usize = 5;

/// One attempt of [`land_core`]: `None`, with nothing recorded, if another
/// process moved a change after the gates looked at it.
fn try_land(repo: &Repository, ids: &[String], queue: &str) -> anyhow::Result<Option<LandReport>> {
    let queue = queue.to_owned();
    let registry = QueueRegistry::load(QueueRegistry::path_in(repo))?;
    let policy = registry.resolve(&queue)?;
    let subs: Vec<Submission> = ids
        .iter()
        .map(|id| load_submission(repo, &SubmissionId::new(id)))
        .collect::<anyhow::Result<_>>()?;

    // The approval gate needs no content — check it before paying for
    // materialization and validation (the core re-checks it either way,
    // against the tips as they stand after any workspace auto-snapshot).
    {
        let refs = OpLog::load(oplog_path(repo))?.refs_now();
        for sub in &subs {
            let attested = attest::evidence(repo, &policy, sub, &attest::tips_in(sub, &refs))?;
            approval_gate(&policy, sub, &attested)?;
        }
    }

    snapshot_workspaces_of(repo, subs.iter().flat_map(|sub| &sub.changes))?;

    let mut cg = ChangeGraph::new();
    let log = OpLog::load(oplog_path(repo))?;
    let refs = log.refs_now();
    let graph = log.graph();
    let landing: Vec<ChangeId> = subs.iter().flat_map(|sub| sub.changes.clone()).collect();
    stack::require_not_folded(&graph, &landing)?;
    let mut sub_tips: Vec<(SubmissionId, Vec<ObjectId>)> = Vec::new();
    for sub in &subs {
        let mut tips = Vec::new();
        for change_id in &sub.changes {
            if let Some(below) = stack::left_behind(&graph, &policy.name, change_id, &landing) {
                eprintln!(
                    "note: {change_id} lands without {below}, the change below it in its stack"
                );
            }
            if let Some(tip) = refs.get(change_id.as_str()) {
                cg.add_change(omoplata_identity::Change::new(
                    change_id.clone(),
                    vec![tip.clone()],
                    Phase::Draft,
                ));
                // What a change below carries does not count if one above it lands
                // too: that one may have resolved it.
                if stack::covered(&graph, change_id, &landing) {
                    continue;
                }
                if let Ok(oid) = tip.as_str().parse::<ObjectId>() {
                    tips.push(oid);
                }
            } else {
                cg.add_change(omoplata_identity::Change::draft(change_id.clone()));
            }
        }
        sub_tips.push((sub.id.clone(), tips));
    }

    // Observe the gate facts against the materialized content (the stored
    // trees, not whatever the working copy has drifted to since). Support is
    // computed relative to the target queue's current landed state.
    let gates = observe_batch_gates(repo, &registry, &refs, &policy.name, &sub_tips, &policy)?;
    if policy.validate.is_some() {
        match gates.validated {
            Some(true) => eprintln!("queue {}: validation PASSED", policy.name),
            _ => eprintln!("queue {}: validation FAILED", policy.name),
        }
    }
    if gates.carried_values > 0 {
        eprintln!(
            "queue {}: content carries {} conflict value(s)",
            policy.name, gates.carried_values
        );
    }

    // Auto-wire reconciliation (ADR-0010, Phase 3): fold the landing content
    // against the queue's *pre-land* base (its true shared ancestor) into the
    // merged trunk. This keeps `reconciled/<queue>` a real merge of concurrent
    // same-file work instead of a last-wins overlay, and it decides conflicts
    // *structurally* — sharper than the definition-support batch check: two
    // line-disjoint edits to one definition merge, incompatible ones become
    // conflict values (§5.4) instead of refusing the batch.
    let single = QueueGates {
        carried_values: gates.carried_values,
        validated: gates.validated,
        keyring: gates.keyring.clone(),
    };
    let advanced = advance_head(
        repo,
        &registry,
        &policy,
        &subs,
        &std::collections::BTreeMap::new(),
        &refs,
        |op_log, rec| {
            if rec.carried > 0 && !policy.allow_carried {
                anyhow::bail!(
                    "queue {} refuses carried conflict values ({} after reconciling the \
                     landing); land on a permissive queue or resolve the conflicting \
                     definition(s) first: {}",
                    policy.name,
                    rec.carried,
                    rec.conflicted.join(", ")
                );
            }
            subs.iter()
                .map(|sub| {
                    Ok(land_submission_in_queue(
                        sub, &policy, &single, &mut cg, op_log,
                    )?)
                })
                .collect::<anyhow::Result<Vec<_>>>()
        },
    )?;
    let Some((rec, results)) = advanced else {
        return Ok(None);
    };

    // Mechanical backport offers (ADR-0009): every sibling queue this landing
    // did not target. The offer is advisory; `omo backport` carries the
    // approval forward with a certificate when content is unchanged.
    let mut siblings: Vec<String> = registry.queues().iter().map(|q| q.name.clone()).collect();
    if !siblings.iter().any(|n| n == "trunk") {
        siblings.push("trunk".to_owned());
    }
    siblings.retain(|n| n != &policy.name);
    let backports = subs
        .iter()
        .flat_map(|sub| {
            siblings
                .iter()
                .map(move |sibling| (sub.id.to_string(), sibling.clone()))
        })
        .collect();

    Ok(Some(LandReport {
        queue: policy.name.clone(),
        landed: results
            .iter()
            .map(|r| (r.submission_id.to_string(), r.message.clone()))
            .collect(),
        rec,
        validated: policy
            .validate
            .as_ref()
            .map(|_| gates.validated == Some(true)),
        backports,
    }))
}

/// `omo reconcile <id...>` — fold several submissions into one merged tree
/// against a queue's landed base, carrying conflicts as values (ADR-0010,
/// Phase 3).
///
/// The queue's current landed state is the submissions' shared base — the real,
/// available common ancestor for *simultaneous* work (each was made against this
/// state). For every touched file, the submissions are folded through the
/// Tier-2 structural driver: `acc` starts at the base and each submission's
/// version is merged in against that fixed base, so edits to different
/// definitions combine and edits to the *same* definition surface as conflict
/// values (§5.4) instead of refusing. The reconciled tree is written to a
/// `reconciled/<queue>` head (switch onto it with `omo switch`), subject to the
/// queue's carried-conflict rule. Returns exit 3 ([`exit::CARRIED`]) when the
/// result carries conflict values (landable, resolve later), 0 when clean.
/// The result of folding a set of submissions into one merged tree against a
/// queue's landed base (ADR-0010, Phase 3).
pub(crate) struct Reconciliation {
    /// The merged tree's object id.
    pub(crate) tip: ObjectId,
    /// How many files the merged tree contains.
    pub(crate) files: usize,
    /// Total conflict values (§5.4) the merged content carries.
    pub(crate) carried: usize,
    /// The paths whose merge produced a conflict.
    pub(crate) conflicted: Vec<String>,
    /// The paths the queue's head had before and has no longer.
    pub(crate) deleted: Vec<String>,
}

/// Fold `subs` through the Tier-2 structural driver against `queue`'s current
/// landed base — their **shared ancestor** — snapshot the merged tree, and
/// report the carried conflict values. Pure computation: it writes no ref and
/// lands nothing, so callers run it *before* landing (when the base is the true
/// pre-batch trunk). Edits to different definitions of one file combine; edits
/// to the same definition ride through as conflict values rather than refusing.
fn reconcile_core(
    repo: &Repository,
    registry: &QueueRegistry,
    log: &OpLog,
    policy: &QueuePolicy,
    subs: &[Submission],
    base_queues: &std::collections::BTreeMap<ChangeId, String>,
) -> anyhow::Result<Reconciliation> {
    let refs_now = log.refs_now();

    // The accumulator starts at the queue's *current* merged trunk — the
    // `reconciled/<queue>` head each change is being reconciled onto.
    let mut acc = trunk_files(repo, registry, &refs_now, &policy.name)?;
    let before: Vec<String> = acc.keys().cloned().collect();
    let mut conflicted: BTreeSet<String> = BTreeSet::new();
    let mut unmergeable: std::collections::BTreeMap<String, ConflictKind> =
        std::collections::BTreeMap::new();

    // Fold each change onto the head using *its own* base — the queue's
    // landed state as of when the change was authored (cross-time, ADR-0010).
    // `merge(base_C, left = head, right = change)` is a valid three-way
    // because the head descends from `base_C` (trunk only advances), so
    // intervening lands and the change's edit combine, and a change built
    // against an older trunk no longer looks like it reverted what landed
    // since. For simultaneous work `base_C` equals the head, collapsing to
    // the previous behavior.
    //
    // A change stacked on another comes after it: its base is that change.
    let mut order: Vec<ChangeId> = subs.iter().flat_map(|s| s.changes.clone()).collect();
    stack::order_by_stack(&log.graph(), &mut order);
    for change_id in &order {
        let Some(tip) = refs_now.get(change_id.as_str()) else {
            continue;
        };
        let Ok(oid) = tip.as_str().parse::<ObjectId>() else {
            continue;
        };
        let content = flatten_values(repo, &oid)?;

        let base_queue = base_queues.get(change_id).unwrap_or(&policy.name);
        let (base, held) = landing_base(
            repo,
            registry,
            log,
            &refs_now,
            &policy.name,
            base_queue,
            change_id,
        )?;
        // Nothing recorded to compare with: the head is as good as it gets.
        let base = base.unwrap_or_else(|| acc.clone());
        let edit = stack::LandingEdit {
            base,
            content,
            held,
        };
        let stack::LandingEdit {
            base,
            content,
            held,
        } = stack::below_landed(repo, log, registry, &policy.name, change_id, edit)?;

        // Deletions first, so a directory the change turned into a file is
        // empty by the time the file goes in (ADR-0034).
        for path in deletions(repo, &base, &content, held.as_ref())? {
            let (before, head) = (base.get(&path), acc.get(&path));
            if omoplata_work::trivial_merge(before, head, None).is_some() {
                acc.remove(&path);
            } else {
                let sides = Sides {
                    base: before,
                    ours: head,
                    theirs: None,
                };
                let kind = tree_merge::unmergeable(repo, &path, sides, ConflictKind::ModifyDelete);
                unmergeable.insert(path, kind);
            }
        }

        for (path, version) in &content {
            let (before, head) = (base.get(path), acc.get(path));
            let sides = Sides {
                base: before,
                ours: head,
                theirs: Some(version),
            };
            // Trivial three-way cases need no merge: when only one side
            // changed, the result is exactly that side (byte for byte — a
            // resolution landing onto the head it resolved must not be
            // re-rendered).
            let merged = match omoplata_work::trivial_merge(before, head, Some(version)) {
                Some(Some(file)) => file.clone(),
                Some(None) => continue, // unchanged here, deleted from the head
                None if head.is_none() => {
                    let kind =
                        tree_merge::unmergeable(repo, path, sides, ConflictKind::ModifyDelete);
                    unmergeable.insert(path.clone(), kind);
                    continue;
                }
                None => match tree_merge::merge_file(repo, path, before, head, version)? {
                    Ok(MergedFile { file, gated }) => {
                        if let Some(out) = gated.filter(|out| out.fresh > 0) {
                            conflicted.insert(path.clone());
                            // Remember base/onto/mine for `omo resolve show`.
                            resolve::record_provenance(
                                repo,
                                &policy.name,
                                change_id,
                                path,
                                &tree_merge::side_term(repo, before)?.unwrap_or_default(),
                                &tree_merge::side_term(repo, head)?.unwrap_or_default(),
                                &out.merged,
                            );
                        }
                        file
                    }
                    Err(kind) => {
                        unmergeable.insert(path.clone(), kind);
                        continue;
                    }
                },
            };
            if head.is_none() && !tree_merge::make_room(&mut acc, &base, &content, path) {
                let sides = Sides {
                    base: before,
                    ours: None,
                    theirs: Some(version),
                };
                let kind = tree_merge::unmergeable(repo, path, sides, ConflictKind::FileDirectory);
                unmergeable.insert(path.clone(), kind);
                continue;
            }
            acc.insert(path.clone(), merged);
        }
    }

    // Only text can carry a conflict value (§5.4), and none can say "no file", so
    // these cannot land at all.
    if !unmergeable.is_empty() {
        let paths: Vec<String> = unmergeable
            .iter()
            .map(|(path, kind)| format!("{path} ({})", kind.as_str()))
            .collect();
        anyhow::bail!(
            "queue {}: {} path(s) changed on both sides and cannot be merged or carried as a \
             conflict value: {}; nothing landed — make them match the queue's head, or land the \
             rest without them",
            policy.name,
            paths.len(),
            paths.join(", ")
        );
    }

    let tip = build_tree(repo, &acc)?;
    Ok(Reconciliation {
        tip,
        files: acc.len(),
        carried: carried_values_in(repo, &acc)?,
        conflicted: conflicted.into_iter().collect(),
        deleted: before
            .into_iter()
            .filter(|path| !acc.contains_key(path))
            .collect(),
    })
}

/// What landing `change` on `queue` diffs it from: the merge base, or `None`
/// for a change with no recorded snapshot, and a tree its working copy had.
///
/// A change already landed on this queue diffs from its own landed tip
/// (ADR-0023): that content is in the head now, so only the edit since is new.
/// A change stacked on another diffs from that one ([`stack::stacked_base`]).
/// Otherwise the base is the queue's landed state as of when the change was
/// started. A backport names the *source* queue it was authored against as
/// `base_queue` instead, so the three-way is a cherry-pick onto the target
/// head (#36).
fn landing_base(
    repo: &Repository,
    registry: &QueueRegistry,
    log: &OpLog,
    refs: &std::collections::BTreeMap<String, CommitId>,
    queue: &str,
    base_queue: &str,
    change: &ChangeId,
) -> anyhow::Result<(Option<TreeFiles>, Option<ObjectId>)> {
    let parse = |id: &CommitId| {
        id.as_str()
            .parse::<ObjectId>()
            .map_err(|_| anyhow::anyhow!("change {change}: {id} is not a valid object id"))
    };
    if let Some((base, _)) = stack::stacked_base(repo, log, registry, queue, change)? {
        return Ok((Some(flatten_values(repo, &base)?), Some(base)));
    }
    let origin =
        omoplata_work::change_origin(log, refs, queue, change, |q| registry.get(q).is_some());
    let base = match origin.base {
        omoplata_work::ChangeBase::PriorLanding(landed) => {
            Some(flatten_values(repo, &parse(landed)?)?)
        }
        omoplata_work::ChangeBase::Authored => match log.authored_refs(change.as_str()) {
            AuthoredBase::At(refs) => Some(trunk_files(repo, registry, &refs, base_queue)?),
            AuthoredBase::Unrecorded => None,
            // Guessing a later base could silently revert other work, so
            // refuse instead (ADR-0029).
            AuthoredBase::Expired => anyhow::bail!(
                "change {change} was authored before the op-log horizon and its authoring base \
                 was not kept; snapshot it again to give it a new base"
            ),
        },
    };
    Ok((base, origin.held.as_ref().map(parse).transpose()?))
}

/// The files of `base` that a change with the tree `content` deleted, given a
/// tree its working copy had (ADR-0034).
fn deletions(
    repo: &Repository,
    base: &TreeFiles,
    content: &TreeFiles,
    held: Option<&ObjectId>,
) -> anyhow::Result<Vec<String>> {
    // Reading `held` is only worth it when something is missing.
    if omoplata_work::deleted_paths(base, content, |_| true)
        .next()
        .is_none()
    {
        return Ok(Vec::new());
    }
    let held = omoplata_work::tree_paths(repo, held)?;
    Ok(
        omoplata_work::deleted_paths(base, content, |path| held.contains(path))
            .cloned()
            .collect(),
    )
}

/// `paths` for a message: the first ten, and how many more there are.
fn name_paths(paths: &[String]) -> String {
    const SHOWN: usize = 10;
    let mut out = paths[..paths.len().min(SHOWN)].join(", ");
    if paths.len() > SHOWN {
        out.push_str(&format!(" and {} more", paths.len() - SHOWN));
    }
    out
}

/// Say on stderr which files a landing took off `queue`'s head.
fn report_deleted(queue: &str, rec: &Reconciliation) {
    if !rec.deleted.is_empty() {
        eprintln!(
            "reconciled/{queue}: {} file(s) deleted: {}",
            rec.deleted.len(),
            name_paths(&rec.deleted)
        );
    }
}

/// How many conflict values (§5.4) `files` carry, whatever the files' types
/// (#36). Only entries that say they hold conflicts are read; text that looks
/// like one is not a conflict (ADR-0032).
fn carried_values_in(repo: &Repository, files: &TreeFiles) -> anyhow::Result<usize> {
    let mut carried = 0;
    for file in files.values().filter(|file| file.kind.is_conflicted()) {
        carried += omoplata_work::read_term(repo, file)?.map_or(0, |f| f.conflicts().count());
    }
    Ok(carried)
}

/// The queue's **merged trunk** content, keyed by path: the maintained
/// `reconciled/<queue>` head if one exists (a true structural merge of
/// concurrent same-file work), otherwise the per-change ref overlay
/// ([`queue_base_files`]).
///
/// Preferring the reconciled head matters: the overlay is last-wins per file, so
/// when two landed changes touch one file it silently keeps only one — the very
/// bug reconciliation exists to fix. Folding onto the reconciled head (and using
/// it as the historical base via `refs_at`) keeps the merge correct across time.
fn trunk_files(
    repo: &Repository,
    registry: &QueueRegistry,
    refs: &std::collections::BTreeMap<String, CommitId>,
    queue: &str,
) -> anyhow::Result<TreeFiles> {
    if let Some(tip) = refs.get(&format!("reconciled/{queue}")) {
        if let Ok(oid) = tip.as_str().parse::<ObjectId>() {
            return Ok(flatten_values(repo, &oid)?);
        }
    }
    queue_base_files(repo, registry, refs, queue, None)
}

/// Merge `subs` onto the queue's head and advance the head, in one hold of the
/// repository lock.
///
/// The head the merge starts from is read under the lock that covers the write.
/// Read any earlier, a landing that finishes in between would be overwritten:
/// both would succeed, and the head would hold only one of them.
///
/// `record` appends what else belongs to the landing, and may refuse it.
/// `checked` is the refs the caller's gates looked at. If a change of `subs` has
/// another tip by now, this records nothing and returns `None`.
fn advance_head<T>(
    repo: &Repository,
    registry: &QueueRegistry,
    policy: &QueuePolicy,
    subs: &[Submission],
    base_queues: &std::collections::BTreeMap<ChangeId, String>,
    checked: &std::collections::BTreeMap<String, CommitId>,
    record: impl FnOnce(&mut OpLog, &Reconciliation) -> anyhow::Result<T>,
) -> anyhow::Result<Option<(Reconciliation, T)>> {
    let _guard = repo.lock()?;
    let path = oplog_path(repo);
    let mut log = OpLog::load(&path)?;
    let refs = log.refs_now();
    let mut changes = subs.iter().flat_map(|sub| &sub.changes);
    if changes.any(|change| refs.get(change.as_str()) != checked.get(change.as_str())) {
        return Ok(None);
    }
    let rec = reconcile_core(repo, registry, &log, policy, subs, base_queues)?;
    let first = log.next_seq();
    let out = record(&mut log, &rec)?;
    write_reconciled_head(&mut log, &policy.name, &rec.tip);
    log.close_step(first);
    log.save(&path)?;
    Ok(Some((rec, out)))
}

/// Point `reconciled/<queue>` at a merged tree, appending a `SetRef` op.
fn write_reconciled_head(op_log: &mut OpLog, queue: &str, tip: &ObjectId) {
    op_log.set_ref(
        format!("reconciled/{queue}"),
        Some(CommitId::new(tip.to_string())),
        None,
    );
}

/// The error of a command that does not try again after [`advance_head`] found
/// a change moved.
fn moved_meanwhile() -> &'static str {
    "a submitted change moved while it was being checked; nothing was recorded, run it again"
}

fn cmd_reconcile(
    repo: Option<PathBuf>,
    ids: Vec<String>,
    queue: String,
    json: bool,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let registry = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
    let policy = registry.resolve(&queue)?;
    let subs: Vec<Submission> = ids
        .iter()
        .map(|id| load_submission(&repo, &SubmissionId::new(id)))
        .collect::<anyhow::Result<_>>()?;

    let refs = OpLog::load(oplog_path(&repo))?.refs_now();
    let advanced = advance_head(
        &repo,
        &registry,
        &policy,
        &subs,
        &std::collections::BTreeMap::new(),
        &refs,
        |_, rec| {
            // A strict queue keeps no carried values; a permissive one does (§5.4).
            anyhow::ensure!(
                rec.carried == 0 || policy.allow_carried,
                "queue {} refuses carried conflict values ({} present after reconciliation); \
                 reconcile against a permissive queue or resolve the conflicts first",
                policy.name,
                rec.carried
            );
            Ok(())
        },
    )?;
    let (rec, ()) = advanced.with_context(moved_meanwhile)?;

    let code = if rec.carried > 0 {
        exit::CARRIED
    } else {
        exit::OK
    };
    if json {
        report::print_json(&report::ReconcileJson {
            queue: &policy.name,
            submissions: subs.iter().map(|s| s.id.to_string()).collect(),
            reconciled: report::ReconciledJson::new(&policy.name, &rec),
        })?;
        return Ok(code);
    }
    let clean = rec.files - rec.conflicted.len();
    println!(
        "reconciled {} submission(s) on {} into reconciled/{} ({}): \
         {clean} file(s) merged clean, {} carrying {} conflict value(s)",
        subs.len(),
        policy.name,
        policy.name,
        rec.tip,
        rec.conflicted.len(),
        rec.carried
    );
    report_deleted(&policy.name, &rec);
    for path in &rec.conflicted {
        println!(
            "  conflict values in {path} (list with `omo conflicts --queue {}`, resolve with `omo resolve`)",
            policy.name
        );
    }
    if rec.carried > 0 {
        eprintln!(
            "reconciled/{}: carries {} conflict value(s) — landable, resolve later (§5.4)",
            policy.name, rec.carried
        );
    }
    Ok(code)
}

/// `omo backport <id> --to <queue>` — land an already-landed submission into a
/// second queue, carrying its approval forward with a certificate (ADR-0009,
/// §5.10 approval carry-forward).
///
/// Each change carries its source-queue approval forward under a *certificate*
/// (§5.10, I5). Two witnesses are admitted, strongest first:
///
/// * **identity** — the change's current tip is byte-identical to the tip that
///   was reviewed and landed in the source queue. Nothing changed, so nothing
///   needs re-review.
/// * **commutation (Tier-0 disjoint support, I10)** — the change *moved* since
///   it landed (it was rebased past intervening landings), but every definition
///   it changed matches the source queue's landed history, and none the reviewer
///   approved was altered. Witnessed by intersecting the *moved* support
///   (`reviewed → current`) with the *novel* support (`source queue minus this
///   change → current`); an empty intersection is the certificate.
///
/// A move that disturbs a definition the review approved cannot be witnessed and
/// refuses with a re-review demand naming the disturbed definitions (I8 — no
/// silent wrong carry). The target queue's own gates (carried values, P9
/// validation) still apply on top.
fn cmd_backport(repo: Option<PathBuf>, id: String, to: String) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let registry = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
    let policy = registry.resolve(&to)?;
    let sub_id = SubmissionId::new(&id);
    let mut sub = load_submission(&repo, &sub_id)?;

    let omoplata_identity::Approval::Approved { reviewer, .. } = sub.approval.clone() else {
        anyhow::bail!(
            "submission {} has no approval to carry forward — approve and land it first",
            sub.id
        );
    };

    let log = OpLog::load(oplog_path(&repo))?;
    let graph = log.graph();
    stack::require_not_folded(&graph, &sub.changes)?;
    let refs = log.refs_now();
    let mut cg = ChangeGraph::new();
    let mut tips: Vec<ObjectId> = Vec::new();
    let mut certificates: Vec<ApprovalCertificate> = Vec::new();
    let mut source_queues: std::collections::BTreeMap<ChangeId, String> =
        std::collections::BTreeMap::new();
    for change_id in &sub.changes {
        let tip = refs.get(change_id.as_str()).ok_or_else(|| {
            anyhow::anyhow!("change {change_id} has no snapshot; nothing to backport")
        })?;
        let Some((source_queue, landed_tip)) = find_landed(&refs, &registry, change_id) else {
            anyhow::bail!(
                "change {change_id} is not landed in any queue; land it first — \
                 backport carries an existing landing's approval forward"
            );
        };
        source_queues.insert(change_id.clone(), source_queue.clone());
        let proof_witness = if &landed_tip == tip {
            format!(
                "identity: content byte-identical to the tip reviewed and landed in {source_queue}"
            )
        } else {
            // The change moved since it landed. Admit the carry-forward only if
            // the move commutes with the review — every definition the reviewer
            // approved is byte-identical in the current content, the move having
            // touched only disjoint definitions (I10). Otherwise refuse, naming
            // what it disturbed (I8 — no silent wrong carry).
            let reviewed_oid = landed_tip.as_str().parse::<ObjectId>().map_err(|_| {
                anyhow::anyhow!("change {change_id}: landed tip {landed_tip} is not an object id")
            })?;
            let current_oid = tip.as_str().parse::<ObjectId>().map_err(|_| {
                anyhow::anyhow!("change {change_id}: tip {tip} is not an object id")
            })?;
            match commutation_witness(
                &repo,
                &registry,
                &refs,
                &source_queue,
                change_id,
                &reviewed_oid,
                &current_oid,
            )? {
                Ok(witness) => witness,
                Err(disturbed) => anyhow::bail!(
                    "change {change_id} moved since it landed in {source_queue}, and the move \
                     disturbed definition(s) the review approved: {}. Approval cannot be carried \
                     forward — re-review and land the new content.",
                    disturbed.join(", ")
                ),
            }
        };
        certificates.push(ApprovalCertificate {
            change_id: change_id.clone(),
            original_commit: landed_tip,
            rebased_commit: tip.clone(),
            approved_by: reviewer.clone(),
            proof_witness,
        });
        cg.add_change(omoplata_identity::Change::new(
            change_id.clone(),
            vec![tip.clone()],
            Phase::Draft,
        ));
        if stack::covered(&graph, change_id, &sub.changes) {
            continue;
        }
        if let Ok(oid) = tip.as_str().parse::<ObjectId>() {
            tips.push(oid);
        }
    }

    for cert in &certificates {
        sub.add_certificate(cert.clone());
    }

    let sub_tips = vec![(sub.id.clone(), tips)];
    let batch = observe_batch_gates(&repo, &registry, &refs, &policy.name, &sub_tips, &policy)?;
    let gates = QueueGates {
        carried_values: batch.carried_values,
        validated: batch.validated,
        keyring: batch.keyring,
    };
    if policy.validate.is_some() {
        match gates.validated {
            Some(true) => eprintln!("queue {}: validation PASSED", policy.name),
            _ => eprintln!("queue {}: validation FAILED", policy.name),
        }
    }

    // A backport is a way into the target queue like any landing (#36): fold
    // it onto the target's merged trunk as a cherry-pick (base = the source
    // queue as the change was authored against it), refuse on a strict queue
    // if that would leave conflict values, and advance `reconciled/<to>`.
    let advanced = advance_head(
        &repo,
        &registry,
        &policy,
        std::slice::from_ref(&sub),
        &source_queues,
        &refs,
        |op_log, rec| {
            anyhow::ensure!(
                rec.carried == 0 || policy.allow_carried,
                "queue {} refuses carried conflict values ({} after reconciling the backport); \
                 backport to a permissive queue or resolve the conflicting definition(s) first: {}",
                policy.name,
                rec.carried,
                rec.conflicted.join(", ")
            );
            Ok(land_submission_in_queue(
                &sub, &policy, &gates, &mut cg, op_log,
            )?)
        },
    )?;
    let (rec, result) = advanced.with_context(moved_meanwhile)?;
    // Persist the certificates only once the backport has landed, so a refused
    // backport mutates nothing.
    save_submission(&repo, &sub)?;
    let commutation = certificates
        .iter()
        .filter(|c| !c.proof_witness.starts_with("identity"))
        .count();
    let identity = certificates.len() - commutation;
    println!(
        "backported {}: {} (approval by {reviewer} carried forward under {} certificate(s): \
         {identity} identity, {commutation} commutation); reconciled/{} advanced to {}",
        result.submission_id,
        result.message,
        certificates.len(),
        policy.name,
        rec.tip
    );
    report_deleted(&policy.name, &rec);
    for cert in &certificates {
        eprintln!("  {}: {}", cert.change_id, cert.proof_witness);
    }
    Ok(())
}

/// Witness whether an approval granted on `reviewed` (the tip landed in
/// `source_queue`) still carries to `current` after the change moved.
///
/// The move is admitted (returns `Ok(witness)`) iff it commutes with the review
/// at definition granularity (Tier-0, I10). Two supports are compared:
///
/// * `moved` — the definitions that differ between `reviewed` and `current`
///   (what the move changed since review);
/// * `novel` — the definitions where `current` differs from the source queue's
///   landed truth *with this change excluded* (`Ssrc`).
///
/// A moved definition that is **also** novel is content the move invented — it
/// matches neither the review nor anything that landed on the source queue, so
/// it was never reviewed. A moved definition that is **not** novel matches an
/// intervening landing: the change simply rebased past already-landed (already
/// reviewed) content on that definition. So the carry is sound exactly when
/// `moved ∩ novel = ∅` — then every definition the reviewer approved is intact
/// and every changed definition came from a reviewed landing.
///
/// A deleted file is novel while the source queue's merged head still holds it:
/// no landing took it away, so nobody reviewed the deletion (ADR-0034).
///
/// The intersection can never *wrongly* admit: matching `Ssrc` on a definition
/// requires some other landed change to actually carry that value, so invented
/// content cannot masquerade as landed. Excluding this change from `Ssrc` also
/// removes the per-file overlay contention with `reviewed`, making the verdict
/// deterministic. On a break it returns `Err(disturbed)` — the qualified names
/// of the offending definitions — so the caller refuses with a re-review
/// demand (I8, no silent wrong carry).
fn commutation_witness(
    repo: &Repository,
    registry: &QueueRegistry,
    refs: &std::collections::BTreeMap<String, CommitId>,
    source_queue: &str,
    change: &ChangeId,
    reviewed: &ObjectId,
    current: &ObjectId,
) -> anyhow::Result<Result<String, Vec<String>>> {
    let reviewed_map = flatten_values(repo, reviewed)?;
    let current_map = flatten_values(repo, current)?;
    // The change's own authored support is recovered against the source
    // queue *minus this change's own landed ref* — so what remains is the
    // definition text the review contributed on top of everything else.
    // `Ssrc`: the source queue's landed truth with this change's own ref
    // removed, so a definition that `current` shares with it can only have
    // come from an intervening landing (not from this change).
    let ssrc = queue_base_files(repo, registry, refs, source_queue, Some(change.as_str()))?;
    let head = trunk_files(repo, registry, refs, source_queue)?;

    let mut files: BTreeSet<&String> = BTreeSet::new();
    files.extend(reviewed_map.keys());
    files.extend(current_map.keys());

    let mut moved_defs: Vec<String> = Vec::new();
    let mut disturbed: Vec<String> = Vec::new();
    for file in files {
        let (reviewed, current) = (reviewed_map.get(file), current_map.get(file));
        if reviewed == current {
            continue; // the move left this file untouched
        }
        let moved = support_of(repo, file, reviewed, current)?;
        // `Ssrc` overlays snapshots, so a file it lacks may simply be one only
        // this change brought. Only the queue's head shows a landed deletion.
        let unlanded_deletion = current.is_none() && head.contains_key(file);
        let novel = if unlanded_deletion {
            moved.clone()
        } else {
            support_of(repo, file, ssrc.get(file), current)?
        };
        // A moved definition that also differs from the source queue's
        // landed truth is content the move invented — unreviewed, and not
        // from any intervening landing. That breaks the carry.
        for def in moved.intersection(&novel) {
            disturbed.push(format!("{file} ({})", pretty_def(def)));
        }
        for def in &moved {
            moved_defs.push(format!("{file} ({})", pretty_def(def)));
        }
    }

    if !disturbed.is_empty() {
        disturbed.sort();
        disturbed.dedup();
        return Ok(Err(disturbed));
    }
    moved_defs.sort();
    moved_defs.dedup();
    let detail = if moved_defs.is_empty() {
        "no definitions moved".to_owned()
    } else {
        moved_defs.join(", ")
    };
    Ok(Ok(format!(
        "commutation (Tier-0 disjoint support, I10): the move rebased past {} definition(s) \
         [{detail}], each matching {source_queue}'s landed history — no definition the review \
         approved was altered",
        moved_defs.len()
    )))
}

/// The support key of a file's kind: executable, symlink or plain (ADR-0031).
const KIND_SUPPORT: &str = "<file kind>";

/// The support of a `base → new` edit at definition granularity, matching the
/// Tier-0 batch check: no support if unchanged, `rust_support` for `.rs` files
/// (whole-file token if unparseable), the whole-file token otherwise. A changed
/// file kind is support of its own, so a `chmod +x` is never invisible.
fn support_of(
    repo: &Repository,
    path: &str,
    base: Option<&TreeFile>,
    new: Option<&TreeFile>,
) -> anyhow::Result<BTreeSet<String>> {
    let mut support = BTreeSet::new();
    if base.map(|f| &f.id) != new.map(|f| &f.id) {
        let text = |file: Option<&TreeFile>| -> anyhow::Result<Option<String>> {
            Ok(tree_merge::side_term(repo, file)?.map(|term| term.render()))
        };
        let by_definition = match (text(base)?, text(new)?) {
            (Some(base), Some(new)) if base == new => Some(BTreeSet::new()),
            (Some(base), Some(new)) if path.ends_with(".rs") => {
                omoplata_work::rust_support(&base, &new)
            }
            _ => None,
        };
        support = by_definition.unwrap_or_else(whole_file_support);
    }
    // A conflict is content, which the definitions above already account for.
    let kind = |file: Option<&TreeFile>| file.map(|f| f.kind.with_conflicts(false));
    if kind(base) != kind(new) {
        support.insert(KIND_SUPPORT.to_owned());
    }
    Ok(support)
}

/// A human-readable definition label — the opaque whole-file token renders as
/// `whole file`, every other key (`fn priority_of`, `impl Q`) passes through.
fn pretty_def(key: &str) -> String {
    if key == omoplata_work::WHOLE_FILE_SUPPORT {
        "whole file".to_owned()
    } else if key == KIND_SUPPORT {
        "file kind".to_owned()
    } else {
        key.to_owned()
    }
}

/// Find the queue (and landed tip) a change is already landed in, if any:
/// `trunk` first (its current ref, then a pre-ADR-0022 one that really is
/// trunk's), then each registered queue.
fn find_landed(
    refs: &std::collections::BTreeMap<String, CommitId>,
    registry: &QueueRegistry,
    change: &ChangeId,
) -> Option<(String, CommitId)> {
    let registered = |q: &str| registry.get(q).is_some();
    if let Some((_, tip)) =
        omoplata_work::find_landing(refs, omoplata_work::TRUNK, change, registered)
    {
        return Some((omoplata_work::TRUNK.to_owned(), tip.clone()));
    }
    for q in registry.queues() {
        if let Some((_, tip)) = omoplata_work::find_landing(refs, &q.name, change, registered) {
            return Some((q.name.clone(), tip.clone()));
        }
    }
    None
}

/// Materialize a batch of submissions' stored trees and observe the queue-gate
/// facts: per-submission **support manifests** (`path -> {definition qualified
/// paths}`, the Tier-0 disjointness input, computed relative to the target
/// queue's current landed state), how many conflict values (§5.4) the content
/// carries, and — when the policy configures one — the P9 validator's verdict
/// over the batch **as one**.
///
/// Support is definition-granular (ADR-0009): the base is the target queue's
/// landed content per file path, and a submission's support for a file is the
/// set of definitions it changed relative to that base — so two submissions
/// that each add a different method to the same `impl`, or edit unrelated
/// functions of one file, have disjoint support and batch. A file identical to
/// base contributes no support; a non-Rust or unparseable file that differs
/// contributes the opaque whole-file token.
///
/// The scratch directory lives under `.omoplata/tmp` (unique per process),
/// split into `base/` (landed state) and `content/` (the submissions, over
/// which carried values and the validator run), and is removed on the way out.
fn observe_batch_gates(
    repo: &Repository,
    registry: &QueueRegistry,
    refs: &std::collections::BTreeMap<String, CommitId>,
    queue: &str,
    sub_tips: &[(SubmissionId, Vec<ObjectId>)],
    policy: &QueuePolicy,
) -> anyhow::Result<BatchGates> {
    let scratch = repo
        .control_dir()
        .join("tmp")
        .join(format!("land-{}", std::process::id()));
    let content_dir = scratch.join("content");
    std::fs::create_dir_all(&content_dir)
        .with_context(|| format!("creating {}", content_dir.display()))?;

    let observe = || -> anyhow::Result<BatchGates> {
        // 1. Base overlay: the target queue's currently-landed content, keyed
        //    by tree-relative path (later landed refs overlay earlier).
        let base = queue_base_files(repo, registry, refs, queue, None)?;

        // 2. Per submission: the support of each file relative to base, and the
        //    conflict values its content carries.
        let mut manifests = Vec::new();
        let mut carried_values = 0usize;
        for (sid, tips) in sub_tips {
            let mut files = TreeFiles::new();
            for (i, tip) in tips.iter().enumerate() {
                let change = flatten_values(repo, tip)?;
                carried_values += carried_values_in(repo, &change)?;
                files.extend(change);
                if policy.validate.is_some() {
                    let sub = sid.as_str().replace(['/', '\\'], "_");
                    let dir = content_dir.join(format!("sub-{sub}/change-{i}"));
                    omoplata_work::materialize(repo, tip, &dir)?;
                }
            }

            let mut manifest: std::collections::BTreeMap<String, BTreeSet<String>> =
                std::collections::BTreeMap::new();
            for (path, file) in &files {
                let before = base.get(path);
                let mut support = support_of(repo, path, before, Some(file))?;
                // Two submissions may add definitions to one new file; that it
                // is new to both is not an overlap.
                if before.is_none() && file.kind.with_conflicts(false) == EntryKind::Blob {
                    support.remove(KIND_SUPPORT);
                }
                if !support.is_empty() {
                    manifest.insert(path.clone(), support);
                }
            }
            manifests.push((sid.clone(), manifest));
        }

        // 3. Validation over the submission content only (not the base overlay).
        let validated = match &policy.validate {
            None => None,
            Some(cmd) => Some(run_dir_validator(cmd, &content_dir)?),
        };
        Ok(BatchGates {
            keyring: omoplata_work::ReviewerKeyring::load_in(repo)?,
            manifests,
            // No line edits: the CLI lands through reconciliation, which is
            // the authority on content (ADR-0016 §4), so the quadratic
            // per-file diff the Tier-0 line rule needs is not paid here.
            line_edits: Vec::new(),
            carried_values,
            validated,
        })
    };

    let gates = observe();
    let _ = std::fs::remove_dir_all(&scratch);
    gates
}

/// The single-element whole-file support token set (non-Rust / unparseable).
fn whole_file_support() -> BTreeSet<String> {
    std::iter::once(omoplata_work::WHOLE_FILE_SUPPORT.to_owned()).collect()
}

/// The target queue's currently-landed content (ADR-0009 base for support).
///
/// The landings that count are [`omoplata_work::landed_on`]'s (ADR-0022): every
/// queue's `public/<queue>/<change>` refs plus, for `trunk`, the pre-ADR-0022
/// `public/<change>` refs that cannot be another queue's; they are overlaid in
/// change-id order. `exclude_change` drops one change's landing, so callers can
/// recover the *rest* of the queue as a base (backport uses it to find a
/// change's own authored support).
fn queue_base_files(
    repo: &Repository,
    registry: &QueueRegistry,
    refs: &std::collections::BTreeMap<String, CommitId>,
    queue: &str,
    exclude_change: Option<&str>,
) -> anyhow::Result<TreeFiles> {
    let mut base = TreeFiles::new();
    // Overlay in change-id order (`landed_on` is keyed by change), whatever
    // each ref's layout, so a mix of old and new refs overlays as before.
    let landings = omoplata_work::landed_on(refs, queue, |q| registry.get(q).is_some())
        .into_iter()
        .filter(|(change, _)| exclude_change != Some(*change));
    for (_, landing) in landings {
        if let Ok(oid) = landing.tip.as_str().parse::<ObjectId>() {
            base.extend(flatten_values(repo, &oid)?);
        }
    }
    Ok(base)
}

/// Run a queue's P9 validator command against a materialized content
/// directory. `{}` in the command is replaced with the directory path; without
/// a placeholder the path is appended as the final argument. Returns whether
/// the command exited zero.
fn run_dir_validator(cmd: &str, dir: &Path) -> anyhow::Result<bool> {
    let dir_str = dir.to_string_lossy();
    let full = if cmd.contains("{}") {
        cmd.replace("{}", &dir_str)
    } else {
        format!("{cmd} {dir_str}")
    };
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(&full)
        .status()
        .with_context(|| format!("running validator `{full}`"))?;
    Ok(status.success())
}

/// `omo queue add …` — register a landing queue with its policy (ADR-0009).
fn cmd_queue_add(
    repo: Option<PathBuf>,
    name: String,
    validate: Option<String>,
    allow_carried: bool,
    approval: &ApprovalPolicyArgs,
    description: Option<String>,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let mut required_reviewers: Vec<String> = Vec::new();
    for r in &approval.reviewer {
        if !required_reviewers.contains(r) {
            required_reviewers.push(r.clone());
        }
    }
    let policy = QueuePolicy {
        name: name.clone(),
        description,
        validate,
        require_approval: !approval.no_approval,
        min_approvals: approval.min_approvals,
        required_reviewers,
        exclude_author: approval.exclude_author,
        require_attested: approval.attested,
        allow_carried,
    };
    // One critical section for both files: the old-shape trunk refs in the new
    // queue's namespace move to `public/trunk/…` before the queue exists, so
    // registering it hands it no landing it never reviewed (ADR-0022, N6). The
    // op log is saved first; a crash before the registry write leaves trunk's
    // landings where trunk still owns them.
    let moved = {
        let _guard = repo.lock()?;
        let reg_path = QueueRegistry::path_in(&repo);
        let mut reg = QueueRegistry::load(&reg_path)?;
        let registered = reg.clone();
        reg.add(policy.clone())?;
        let log_path = oplog_path(&repo);
        let mut log = OpLog::load(&log_path)?;
        let moved = omoplata_work::migrate_captured_legacy_refs(&mut log, &name, |q| {
            registered.get(q).is_some()
        });
        if !moved.is_empty() {
            log.save(&log_path)?;
        }
        reg.save(&reg_path)?;
        moved
    };
    for (old, new) in &moved {
        println!("moved trunk landing {old} -> {new} (it is not a {name} landing)");
    }
    println!("registered queue {name} ({})", describe_policy(&policy));
    Ok(())
}

/// `omo queue list` — print every queue (including the implicit trunk).
fn cmd_queue_list(repo: Option<PathBuf>) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let reg = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
    if reg.get("trunk").is_none() {
        let trunk = QueuePolicy::trunk();
        println!("trunk  {} [implicit]", describe_policy(&trunk));
    }
    for q in reg.queues() {
        println!("{}  {}", q.name, describe_policy(q));
    }
    Ok(())
}

/// `omo queue remove <name>` — drop a queue from the registry.
fn cmd_queue_remove(repo: Option<PathBuf>, name: String) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    QueueRegistry::mutate_locked(&repo, |reg| {
        reg.remove(&name)?;
        Ok(())
    })?;
    println!("removed queue {name}");
    Ok(())
}

/// `omo remote add <name> <path> [--token T]` — register a remote (ADR-0010).
fn cmd_remote_add(
    repo: Option<PathBuf>,
    name: String,
    path: PathBuf,
    token: Option<String>,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    // A networked remote URL is stored verbatim; a filesystem path is canonicalized
    // when it exists, so the remote resolves from any working directory.
    let stored = if sync::remote_base(&path.to_string_lossy()).is_some() {
        path.clone()
    } else {
        path.canonicalize().unwrap_or_else(|_| path.clone())
    };
    let (name, stored_for_reg, token) = (name, stored.clone(), token);
    RemoteRegistry::mutate_locked(&repo, move |reg| {
        reg.add(name, stored_for_reg, token)?;
        Ok(())
    })?;
    println!("added remote {}", stored.display());
    Ok(())
}

/// The bearer token to present to a remote: the registered remote's stored
/// token, else the `OMO_TOKEN` environment variable, else `None` (open remote).
fn resolve_token(registered: Option<&str>) -> Option<String> {
    registered
        .map(str::to_owned)
        .or_else(|| std::env::var("OMO_TOKEN").ok().filter(|t| !t.is_empty()))
}

/// `omo remote list` — print `name  <path>` for each registered remote.
fn cmd_remote_list(repo: Option<PathBuf>) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let reg = RemoteRegistry::load(RemoteRegistry::path_in(&repo))?;
    if reg.remotes().is_empty() {
        println!("(no remotes registered)");
        return Ok(());
    }
    for r in reg.remotes() {
        println!("{} {}", r.name, r.path.display());
    }
    Ok(())
}

/// `omo remote remove <name>` — drop a remote from the registry.
fn cmd_remote_remove(repo: Option<PathBuf>, name: String) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let name_for_reg = name.clone();
    RemoteRegistry::mutate_locked(&repo, move |reg| {
        reg.remove(&name_for_reg)?;
        Ok(())
    })?;
    println!("removed remote {name}");
    Ok(())
}

/// `omo fetch <remote>` — replicate a remote's landed state into local
/// remote-tracking refs (ADR-0010, Phase 1).
///
/// Resolves `<remote>` to a registered name or a bare repo path, opens that
/// omoplata store, and for every `public/*` ref it advertises copies the object
/// closure into the local store and records the tip under `remotes/<name>/<ref>`
/// through the op log. Private `ws/*` refs are never fetched — a workspace's
/// in-progress tip is not shareable until it lands. Landing itself is not
/// performed here (that is ADR-0010 Phase 2); this is pure, idempotent
/// replication of already-public content.
fn cmd_fetch(repo: Option<PathBuf>, remote: String) -> anyhow::Result<()> {
    let repo_path = resolve(repo)?;
    let repo = Repository::open(&repo_path)?;
    let registry = RemoteRegistry::load(RemoteRegistry::path_in(&repo))?;

    // A registered name wins; otherwise treat the argument as a target (path or
    // http:// URL), named by itself, so `omo fetch ../peer` works without a
    // prior `remote add`.
    let (name, target, token) = match registry.get(&remote) {
        Some(r) => (
            r.name.clone(),
            r.path.to_string_lossy().into_owned(),
            resolve_token(r.token.as_deref()),
        ),
        None => (remote.clone(), remote.clone(), resolve_token(None)),
    };

    // The remote's landed (`public/*`) refs, and a way to pull each object — over
    // http for an `omo serve` daemon, or straight from the local repo otherwise.
    type Puller = Box<dyn FnMut(&ObjectId) -> anyhow::Result<usize>>;
    let (public, mut pull): (Vec<(String, CommitId)>, Puller) = if let Some(authority) =
        sync::remote_base(&target)
    {
        let refs = sync::fetch_refs(&authority, token.as_deref())?;
        let public = refs
            .into_iter()
            .filter(|(k, _)| k.starts_with("public/"))
            .map(|(k, v)| (k, CommitId::new(v)))
            .collect();
        let local = Repository::open(&repo_path)?;
        let authority = authority.clone();
        let token = token.clone();
        let pull = move |oid: &ObjectId| -> anyhow::Result<usize> {
            pull_closure_http(&authority, token.as_deref(), &local, oid)
        };
        (public, Box::new(pull))
    } else {
        let remote_repo = Repository::open(&target).with_context(|| {
                format!(
                    "cannot open remote {name:?} at {target} — register it with `omo remote add`, \
                     pass a path to an omoplata repo, an http:// URL of an `omo serve` daemon, or an https:// URL of a hosting forge"
                )
            })?;
        let refs = OpLog::load(oplog_path(&remote_repo))?.refs_now();
        let public = refs
            .into_iter()
            .filter(|(k, _)| k.starts_with("public/"))
            .collect();
        let local = Repository::open(&repo_path)?;
        let pull = move |oid: &ObjectId| -> anyhow::Result<usize> {
            omoplata_work::copy_closure(&remote_repo, &local, oid).map_err(Into::into)
        };
        (public, Box::new(pull))
    };

    if public.is_empty() {
        println!("fetched {name}: nothing landed to fetch (no public refs)");
        return Ok(());
    }

    let mut objects = 0usize;
    let mut tracking: Vec<(String, CommitId)> = Vec::new();
    for (refname, tip) in &public {
        let oid = tip.as_str().parse::<ObjectId>().map_err(|_| {
            anyhow::anyhow!("remote ref {refname} tip {tip} is not a valid object id")
        })?;
        objects += pull(&oid)?;
        tracking.push((format!("remotes/{name}/{refname}"), tip.clone()));
    }

    let refs_written = tracking.len();
    OpLog::mutate_locked(&repo, |log| {
        for (refname, tip) in &tracking {
            log.set_ref(refname.clone(), Some(tip.clone()), None);
        }
        Ok(())
    })?;
    println!("fetched {name}: {objects} object(s), {refs_written} ref(s) into remotes/{name}/*");
    Ok(())
}

/// Pull the object closure rooted at `root` from an `omo serve` authority into
/// `local`, requesting each missing object over `GET /object/<id>`. Returns how
/// many objects were newly written (content-addressed, so re-fetch is cheap).
fn pull_closure_http(
    authority: &str,
    token: Option<&str>,
    local: &Repository,
    root: &ObjectId,
) -> anyhow::Result<usize> {
    let mut stack = vec![root.clone()];
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Staged objects publish together as one pack once the closure is complete
    // (ADR-0024), so a failed fetch never leaves a tree without its children.
    let mut batch = local.batch();
    while let Some(id) = stack.pop() {
        if !seen.insert(id.to_string()) {
            continue;
        }
        if local.has_object(&id) {
            // Already present, but still walk its children in case they are not.
            if let Ok(Object::Tree(tree)) = local.read_object(&id) {
                for entry in tree.entries() {
                    stack.push(entry.id.clone());
                }
            }
            continue;
        }
        let bytes = sync::fetch_object(authority, &id.to_string(), token)?;
        let obj =
            Object::deserialize(&bytes).map_err(|e| anyhow::anyhow!("remote object {id}: {e}"))?;
        if let Object::Tree(tree) = &obj {
            for entry in tree.entries() {
                stack.push(entry.id.clone());
            }
        }
        batch.write(&obj)?;
    }
    Ok(batch.commit()?.published)
}

/// `omo push <remote> <id>` — land a local submission on a remote through the
/// remote's landing policy (ADR-0010, Phase 2).
///
/// The remote is the **landing authority**: this replicates the submission's
/// change content into the remote store and records the submission (so its
/// approval and any certificates travel), then runs the *remote's* queue policy
/// against the *remote's* landed state — the carried-conflict rule, P9
/// validation, and definition-granular batch disjointness are all re-checked
/// there, and the landing itself happens under the remote's lock. The client
/// cannot bypass the remote's gates; it can only propose content the remote then
/// re-validates against its own trunk.
///
/// Approval authenticity is the one thing still taken on trust here — the remote
/// honours the submission's recorded approval rather than re-deriving who
/// approved it (a signed/attested approval is later work) — but content
/// soundness (builds, disjoint, no carried conflicts on a strict queue) is
/// enforced by the remote, not assumed.
fn cmd_push(
    repo: Option<PathBuf>,
    remote: String,
    id: String,
    queue: String,
    enqueue: bool,
) -> anyhow::Result<()> {
    let local = Repository::open(resolve(repo)?)?;
    let ResolvedRemote {
        name,
        target,
        token,
    } = resolve_remote(&local, &remote)?;

    let sub = load_submission(&local, &SubmissionId::new(&id))?;

    // Resolve each change's tip in the local op log.
    let log = OpLog::load(oplog_path(&local))?;
    let local_refs = log.refs_now();
    let graph = log.graph();
    stack::require_not_folded(&graph, &sub.changes)?;
    stack::warn_of_push(&graph, &queue, &sub.changes, &name);
    let mut tips: Vec<(ChangeId, CommitId)> = Vec::new();
    for change_id in &sub.changes {
        let tip = local_refs
            .get(change_id.as_str())
            .ok_or_else(|| anyhow::anyhow!("change {change_id} has no snapshot to push"))?;
        tips.push((change_id.clone(), tip.clone()));
    }

    // Networked transport: gather the object closure and POST it to the
    // authority, which runs the land server-side.
    if let Some(authority) = sync::remote_base(&target) {
        let mut objects: Vec<(String, String)> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (_cid, tip) in &tips {
            let oid = tip
                .as_str()
                .parse::<ObjectId>()
                .map_err(|_| anyhow::anyhow!("change tip {tip} is not a valid object id"))?;
            gather_closure(&local, &oid, &mut objects, &mut seen)?;
        }
        let payload = sync::PushPayload {
            queue: queue.clone(),
            submission: sub.clone(),
            tips: tips
                .iter()
                .map(|(c, t)| (c.to_string(), t.to_string()))
                .collect(),
            objects,
        };
        let result = if enqueue {
            sync::enqueue(&authority, &payload, token.as_deref())?
        } else {
            sync::push(&authority, &payload, token.as_deref())?
        };
        if !result.ok {
            anyhow::bail!("{}", result.message);
        }
        println!(
            "pushed {} to {name} (queue {queue}): {}",
            sub.id, result.message
        );
        warn_of_kept_files(&local, &log, &sub, &queue, &name)?;
        return Ok(());
    }

    // Local-path transport: open the remote repo, replicate the closure into it,
    // and land in-process under the remote's lock.
    let remote_repo = Repository::open(&target).with_context(|| {
        format!(
            "cannot open remote {name:?} at {target} — register it with `omo remote add`, \
             pass a path to an omoplata repo, an http:// URL of an `omo serve` daemon, or an https:// URL of a hosting forge"
        )
    })?;
    for (_cid, tip) in &tips {
        let oid = tip
            .as_str()
            .parse::<ObjectId>()
            .map_err(|_| anyhow::anyhow!("change tip {tip} is not a valid object id"))?;
        omoplata_work::copy_closure(&local, &remote_repo, &oid)?;
    }
    let message = if enqueue {
        enqueue_pushed(&remote_repo, &queue, &sub, &tips)?
    } else {
        land_pushed(&remote_repo, &queue, &sub, &tips)?
    };
    println!("pushed {} to {name} (queue {queue}): {message}", sub.id);
    warn_of_kept_files(&local, &log, &sub, &queue, &name)
}

/// Say which deletions in `sub` the push to `remote` did not carry (ADR-0034).
///
/// A push sends trees. The remote cannot tell a file the author deleted from
/// one that was never in the author's workspace, so it keeps both.
fn warn_of_kept_files(
    local: &Repository,
    log: &OpLog,
    sub: &Submission,
    queue: &str,
    remote: &str,
) -> anyhow::Result<()> {
    let registry = QueueRegistry::load(QueueRegistry::path_in(local))?;
    let refs = log.refs_now();
    // A queue only the remote has was worked on from the local trunk.
    let queue = if refs.contains_key(&format!("reconciled/{queue}")) {
        queue
    } else {
        omoplata_work::TRUNK
    };
    let mut kept = BTreeSet::new();
    for change in &sub.changes {
        let Some(tip) = refs.get(change.as_str()).map(|tip| tip.as_str().parse()) else {
            continue;
        };
        // The push is done; a base that is gone only means there is nothing to
        // compare with.
        let Ok((Some(base), held)) =
            landing_base(local, &registry, log, &refs, queue, queue, change)
        else {
            continue;
        };
        let content = flatten_values(local, &tip?)?;
        kept.extend(deletions(local, &base, &content, held.as_ref())?);
    }
    if !kept.is_empty() {
        let kept: Vec<String> = kept.into_iter().collect();
        eprintln!(
            "warning: a push does not carry deletions; {remote} keeps {} file(s) you deleted, if \
             it has them: {}",
            kept.len(),
            name_paths(&kept)
        );
    }
    Ok(())
}

/// A remote resolved for a client command: its display name, where it is (a
/// path or URL), and the bearer token to present.
pub(crate) struct ResolvedRemote {
    pub(crate) name: String,
    pub(crate) target: String,
    pub(crate) token: Option<String>,
}

/// Resolve `remote` against `local`'s registry: a registered name wins;
/// otherwise it is a bare path or URL, with `OMO_TOKEN` as its token.
pub(crate) fn resolve_remote(local: &Repository, remote: &str) -> anyhow::Result<ResolvedRemote> {
    let registry = RemoteRegistry::load(RemoteRegistry::path_in(local))?;
    Ok(match registry.get(remote) {
        Some(r) => ResolvedRemote {
            name: r.name.clone(),
            target: r.path.to_string_lossy().into_owned(),
            token: resolve_token(r.token.as_deref()),
        },
        None => ResolvedRemote {
            name: remote.to_owned(),
            target: remote.to_owned(),
            token: resolve_token(None),
        },
    })
}

/// The ADR-0026 admission check, run while the caller holds `repo`'s lock:
/// refuse a push that would move a waiting submission's change or replace
/// its record, and report an identical re-push of one waiting in `queue`.
fn admit_pushed(
    repo: &Repository,
    refs: &std::collections::BTreeMap<String, CommitId>,
    queue: &str,
    submission: &Submission,
    tips: &[(ChangeId, CommitId)],
) -> anyhow::Result<omoplata_work::PushAdmission> {
    let lq = LandingQueue::load(LandingQueue::path_in(repo))?;
    Ok(omoplata_work::admit_push(
        &lq,
        refs,
        |id| load_submission(repo, id).ok(),
        submission,
        queue,
        tips,
    )?)
}

/// Queue a pushed submission on `repo` for its runner (ADR-0026) — the
/// server side of `omo push --enqueue`, for both transports.
///
/// The approval gate runs now, against `repo`'s keyring and the pushed tips,
/// so a push the queue would refuse for want of review fails at the door.
/// Everything else (carried values, validation, reconciliation) is the
/// runner's, at the entry's turn. Under one hold of the lock it then admits
/// the push ([`omoplata_work::admit_push`]), stores the submission, moves the
/// pushed changes' refs, and enqueues. A crash after the refs move and
/// before the enqueue leaves the push unqueued; pushing again completes it.
/// Returns the human message naming the entry.
fn enqueue_pushed(
    repo: &Repository,
    queue: &str,
    submission: &Submission,
    tips: &[(ChangeId, CommitId)],
) -> anyhow::Result<String> {
    attest::require_own_refs(submission, tips)?;
    let registry = QueueRegistry::load(QueueRegistry::path_in(repo))?;
    let policy = registry.resolve(queue)?;
    approval_gate(
        &policy,
        submission,
        &attest::evidence(repo, &policy, submission, tips)?,
    )?;

    let _guard = repo.lock()?;
    let log_path = oplog_path(repo);
    let mut log = OpLog::load(&log_path)?;
    let refs = log.refs_now();
    match admit_pushed(repo, &refs, &policy.name, submission, tips)? {
        omoplata_work::PushAdmission::AlreadyQueued(seq) => {
            let lq = LandingQueue::load(LandingQueue::path_in(repo))?;
            let position = queue_position(&lq, &policy.name, seq);
            Ok(format!(
                "already queued in {} as {seq} (position {position})",
                policy.name
            ))
        }
        omoplata_work::PushAdmission::Admit => {
            save_submission(repo, submission)?;
            let moved = tips
                .iter()
                .filter(|(cid, tip)| refs.get(cid.as_str()) != Some(tip))
                .count();
            if moved > 0 {
                for (cid, tip) in tips {
                    if refs.get(cid.as_str()) != Some(tip) {
                        log.set_ref(cid.to_string(), Some(tip.clone()), None);
                    }
                }
                log.save(&log_path)?;
            }
            let lq_path = LandingQueue::path_in(repo);
            let mut lq = LandingQueue::load(&lq_path)?;
            let seq = lq.enqueue(submission.id.clone(), policy.name.clone())?;
            lq.save(&lq_path)?;
            let position = queue_position(&lq, &policy.name, seq);
            Ok(format!(
                "queued in {} as {seq} (position {position})",
                policy.name
            ))
        }
    }
}

/// 1-based position of entry `seq` among `queue`'s waiting entries.
fn queue_position(lq: &LandingQueue, queue: &str, seq: omoplata_work::EntrySeq) -> usize {
    lq.pending_in(Some(queue))
        .position(|e| e.seq == seq)
        .map_or(0, |i| i + 1)
}

/// Land a pushed submission on `repo` through *its* queue policy — the shared
/// server-side of `omo push`, run by both the local-path transport (the client
/// opens the remote repo directly) and the networked `omo serve` daemon.
///
/// `tips` are `(change id, tip commit)` pairs whose object closures are assumed
/// already present in `repo`. It records each change's ref (so the
/// reconciliation and the land resolve the pushed content), runs the queue's
/// gates against the repo's landed state, reconciles into the merged trunk, and
/// lands — all under the repo's lock. Returns the human land message.
fn land_pushed(
    repo: &Repository,
    queue: &str,
    submission: &Submission,
    tips: &[(ChangeId, CommitId)],
) -> anyhow::Result<String> {
    // A push may only move the refs of the submission's own changes, each at
    // most once, and never a ref the authority owns.
    attest::require_own_refs(submission, tips)?;
    let registry = QueueRegistry::load(QueueRegistry::path_in(repo))?;
    let policy = registry.resolve(queue)?;
    // Attestations are checked against THIS repository's trusted keys and the
    // pushed tips: the client's say-so about who approved counts for nothing
    // on a queue that requires attestation (ADR-0018).
    approval_gate(
        &policy,
        submission,
        &attest::evidence(repo, &policy, submission, tips)?,
    )?;

    // Record each change's tip so refs_now (used by the reconciliation and the
    // land) resolves the pushed content — otherwise a freshly pushed change is
    // invisible to the reconcile step.
    //
    // A synchronous push obeys the same freeze as a queued one (ADR-0026): it
    // may not move a change of a submission waiting in the queue.
    {
        let _guard = repo.lock()?;
        let log_path = oplog_path(repo);
        let mut log = OpLog::load(&log_path)?;
        let current = log.refs_now();
        admit_pushed(repo, &current, &policy.name, submission, tips)?;
        if tips
            .iter()
            .any(|(cid, tip)| current.get(cid.as_str()) != Some(tip))
        {
            for (cid, tip) in tips {
                if current.get(cid.as_str()) != Some(tip) {
                    log.set_ref(cid.to_string(), Some(tip.clone()), None);
                }
            }
            log.save(&log_path)?;
        }
    }

    let mut cg = ChangeGraph::new();
    let mut oid_tips: Vec<ObjectId> = Vec::new();
    for (cid, tip) in tips {
        cg.add_change(omoplata_identity::Change::new(
            cid.clone(),
            vec![tip.clone()],
            Phase::Draft,
        ));
        if let Ok(oid) = tip.as_str().parse::<ObjectId>() {
            oid_tips.push(oid);
        }
    }

    let log = OpLog::load(oplog_path(repo))?;
    let refs = log.refs_now();
    // Reconciliation reads change content from this snapshot, while the
    // approval gate (attestations included) was checked against `tips`.
    attest::require_unmoved(&refs, tips)?;
    let sub_tips = vec![(submission.id.clone(), oid_tips)];
    let batch = observe_batch_gates(repo, &registry, &refs, &policy.name, &sub_tips, &policy)?;
    let gates = QueueGates {
        carried_values: batch.carried_values,
        validated: batch.validated,
        keyring: batch.keyring,
    };
    if policy.validate.is_some() {
        match gates.validated {
            Some(true) => eprintln!("queue {}: validation PASSED", policy.name),
            _ => eprintln!("queue {}: validation FAILED", policy.name),
        }
    }

    // The lock was released for validation, so a queued push may have arrived
    // meanwhile: admit again, and store the record and land, under one hold of
    // the lock (ADR-0026, W1/W6).
    let advanced = advance_head(
        repo,
        &registry,
        &policy,
        std::slice::from_ref(submission),
        &std::collections::BTreeMap::new(),
        &refs,
        |op_log, rec| {
            anyhow::ensure!(
                rec.carried == 0 || policy.allow_carried,
                "queue {} refuses carried conflict values ({} after reconciling the push): {}",
                policy.name,
                rec.carried,
                rec.conflicted.join(", ")
            );
            let now = op_log.refs_now();
            admit_pushed(repo, &now, &policy.name, submission, tips)?;
            attest::require_unmoved(&now, tips)?;
            save_submission(repo, submission)?;
            Ok(land_submission_in_queue(
                submission, &policy, &gates, &mut cg, op_log,
            )?)
        },
    )?;
    let (rec, result) = advanced.with_context(moved_meanwhile)?;
    Ok(format!(
        "{} (reconciled/{} advanced to {})",
        result.message, policy.name, rec.tip
    ))
}

/// Server entry for `POST /push` (ADR-0010 networked transport): write the
/// pushed object closure into the repo, then land the submission through its
/// policy. Called by the `omo serve` daemon; returns the land message.
pub(crate) fn accept_push(repo_path: &Path, payload: sync::PushPayload) -> anyhow::Result<String> {
    let repo = Repository::open(repo_path)?;
    // One pack for the whole pushed closure (ADR-0024): all of it becomes
    // visible together, or none of it.
    let mut batch = repo.batch();
    for (_id, hex) in &payload.objects {
        let obj = sync::object_from_hex(hex)?;
        batch.write(&obj)?;
    }
    batch.commit()?;
    let tips: Vec<(ChangeId, CommitId)> = payload
        .tips
        .iter()
        .map(|(c, t)| (ChangeId::new(c.clone()), CommitId::new(t.clone())))
        .collect();
    land_pushed(&repo, &payload.queue, &payload.submission, &tips)
}

/// Server entry for `POST /enqueue` (ADR-0026): write the pushed object
/// closure into the repo, then queue the submission for the repo's runner.
pub(crate) fn accept_enqueue(
    repo_path: &Path,
    payload: sync::PushPayload,
) -> anyhow::Result<String> {
    let repo = Repository::open(repo_path)?;
    let mut batch = repo.batch();
    for (_id, hex) in &payload.objects {
        batch.write(&sync::object_from_hex(hex)?)?;
    }
    batch.commit()?;
    let tips: Vec<(ChangeId, CommitId)> = payload
        .tips
        .iter()
        .map(|(c, t)| (ChangeId::new(c.clone()), CommitId::new(t.clone())))
        .collect();
    enqueue_pushed(&repo, &payload.queue, &payload.submission, &tips)
}

/// Walk the object closure rooted at `root`, appending `(id, hex)` for each
/// object (deduplicated by `seen`) — the push-side of replication over the wire.
fn gather_closure(
    repo: &Repository,
    root: &ObjectId,
    out: &mut Vec<(String, String)>,
    seen: &mut std::collections::HashSet<String>,
) -> anyhow::Result<()> {
    let mut stack = vec![root.clone()];
    while let Some(id) = stack.pop() {
        if !seen.insert(id.to_string()) {
            continue;
        }
        let obj = repo.read_object(&id)?;
        if let Object::Tree(tree) = &obj {
            for entry in tree.entries() {
                stack.push(entry.id.clone());
            }
        }
        out.push((id.to_string(), sync::to_hex(&obj.serialize())));
    }
    Ok(())
}

/// `omo serve` — run the networked landing-authority daemon (ADR-0010).
///
/// `token` (else the `OMO_TOKEN` environment variable) enables bearer-token
/// auth; unset serves openly for loopback / a trusted network.
fn cmd_serve(repo: Option<PathBuf>, addr: String, token: Option<String>) -> anyhow::Result<()> {
    let repo_path = resolve(repo)?;
    // Fail fast if it is not an omoplata repository.
    Repository::open(&repo_path)
        .with_context(|| format!("{} is not an omoplata repository", repo_path.display()))?;
    let token = token.or_else(|| std::env::var("OMO_TOKEN").ok().filter(|t| !t.is_empty()));
    sync::serve(repo_path, &addr, token)
}

/// The approval part of [`describe_policy`]: `required` for the default
/// single-approval rule, else the threshold and named reviewers (ADR-0015).
fn describe_approval(q: &QueuePolicy) -> String {
    if !q.require_approval {
        return "waived".to_owned();
    }
    let min = q.effective_min_approvals();
    if min == 1 && q.required_reviewers.is_empty() && !q.exclude_author && !q.require_attested {
        return "required".to_owned();
    }
    let mut out = format!("{min}");
    if !q.required_reviewers.is_empty() {
        out.push_str(&format!(" incl:{}", q.required_reviewers.join(",")));
    }
    if q.exclude_author {
        out.push_str(" not-author");
    }
    if q.require_attested {
        out.push_str(" attested");
    }
    out
}

/// One-line human summary of a queue policy.
fn describe_policy(q: &QueuePolicy) -> String {
    format!(
        "approval={} carried={} validate={}",
        describe_approval(q),
        if q.allow_carried {
            "allowed"
        } else {
            "refused"
        },
        q.validate.as_deref().unwrap_or("(none)")
    )
}

/// `omo ref set <name> <commit>` — append a `SetRef` op and persist.
///
/// The whole load -> append -> save cycle runs under the repository's exclusive
/// advisory lock ([`OpLog::mutate_locked`], ADR-0008) so concurrent `omo`
/// processes serialize and no ref update is lost.
fn cmd_ref_set(repo: Option<PathBuf>, name: String, commit: String) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let seq = OpLog::mutate_locked(&repo, |log| {
        Ok(log
            .set_ref(name.clone(), Some(CommitId::new(commit.clone())), None)
            .seq)
    })?;
    println!("#{seq} set-ref {name} -> {commit}");
    Ok(())
}

/// `omo ref list` — print `name commit` for the current ref state.
fn cmd_ref_list(repo: Option<PathBuf>) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let log = OpLog::load(oplog_path(&repo))?;
    let refs = log.refs_now();
    if refs.is_empty() {
        // An explicit marker (on stderr, so stdout stays parseable) instead of
        // silence, which reads as a hang in captured logs (#35).
        eprintln!("(no refs)");
    }
    for (name, commit) in refs {
        println!("{name} {commit}");
    }
    Ok(())
}

/// `omo op log` — print the operation log newest-first.
fn cmd_op_log(repo: Option<PathBuf>) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let log = OpLog::load(oplog_path(&repo))?;
    if log.operations().is_empty() && log.checkpoint().is_none() {
        eprintln!("(no operations)");
    }
    for op in log.operations().iter().rev() {
        match &op.note {
            Some(note) => println!("#{} {} [{note}]", op.seq, op.kind.summary()),
            None => println!("#{} {}", op.seq, op.kind.summary()),
        }
    }
    if let Some(cp) = log.checkpoint() {
        println!(
            "#{} checkpoint: {} ref(s), {} authoring base(s); operations before #{} expired",
            cp.next.saturating_sub(1),
            cp.refs.len(),
            cp.authored.len(),
            cp.next
        );
    }
    Ok(())
}

/// `omo revset <expr>` — evaluate over current refs and print matching ids.
fn cmd_revset(repo: Option<PathBuf>, expr: String) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let log = OpLog::load(oplog_path(&repo))?;
    // Phase lookup is empty for now (phases live in `omoplata-identity`).
    // Registered queue names feed `landed()`'s ref-namespace disambiguation
    // (ADR-0009).
    let queues = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
    let refs = log.refs_now();
    let mut ctx =
        MapContext::new(refs.clone()).with_queues(queues.queues().iter().map(|q| q.name.clone()));
    // `queued(<queue>)` reads the persistent landing queue (ADR-0020).
    for (name, tips) in landq::queued_sets(&repo, &refs)? {
        ctx = ctx.with_queued(name, tips);
    }
    for commit in omoplata_work::query(&expr, &ctx)? {
        println!("{commit}");
    }
    Ok(())
}

pub(crate) fn resolve(path: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match path {
        Some(p) => Ok(p),
        None => std::env::current_dir().context("could not determine current directory"),
    }
}

fn cmd_init(path: Option<PathBuf>) -> anyhow::Result<()> {
    let root = resolve(path)?;
    let repo = Repository::init(&root)
        .with_context(|| format!("failed to initialize repository at {}", root.display()))?;
    println!(
        "Initialized empty omoplata repository in {}",
        repo.control_dir().display()
    );
    Ok(())
}

/// `omo hash <path>` — store a file as a blob and print its id.
fn cmd_hash(repo: Option<PathBuf>, path: PathBuf) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let bytes = if path.as_os_str() == "-" {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .context("failed to read stdin")?;
        buf
    } else {
        std::fs::read(&path).with_context(|| format!("failed to read file {}", path.display()))?
    };

    let id = repo.write_blob(bytes)?;
    println!("{id}");
    Ok(())
}

/// `omo repack [--loose]` — fold loose objects and packs into one pack, or
/// write every packed object back out as a loose file.
fn cmd_repack(repo: Option<PathBuf>, loose: bool) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    if loose {
        let stats = repo.unpack()?;
        println!(
            "unpacked {} object(s) from {} pack(s) into loose files",
            stats.written, stats.packs_removed
        );
        return Ok(());
    }
    let before = repo.object_counts()?;
    let stats = repo.repack()?;
    match &stats.pack {
        Some(pack) => println!(
            "packed {} object(s) into {pack} (removed {} loose file(s), {} pack(s))",
            stats.written, stats.loose_removed, stats.packs_removed
        ),
        None => println!(
            "already packed: {} object(s) in {} pack(s), 0 loose",
            before.packed, before.packs
        ),
    }
    let after = repo.object_counts()?;
    println!(
        "{}",
        pack_size_line(after.packed_bytes, after.packed_raw_bytes)
    );
    Ok(())
}

/// `omo gc` — mark from every id the control directory names, sweep the rest
/// (ADR-0029).
fn cmd_gc(repo: Option<PathBuf>, grace: std::time::Duration, dry_run: bool) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let report = omoplata_work::collect_garbage(&repo, grace, dry_run)?;
    let s = &report.sweep;
    let verb = if dry_run { "would remove" } else { "removed" };
    println!(
        "{} object(s), {} reachable from {} root id(s); {verb} {} ({}), kept {} younger than {}",
        s.objects,
        report.reachable,
        report.roots,
        s.removed,
        human_bytes(s.removed_bytes),
        s.young,
        humantime_secs(grace.as_secs())
    );
    if report.missing > 0 {
        eprintln!(
            "note: {} named id(s) have no stored object (left as they were)",
            report.missing
        );
    }
    if let Some(pack) = &s.pack {
        println!(
            "packed the survivors into {pack} (removed {} loose file(s), {} pack(s))",
            s.loose_removed, s.packs_removed
        );
    }
    Ok(())
}

/// `3600` -> `1h`, `90` -> `90s`: the largest unit that divides evenly.
fn humantime_secs(secs: u64) -> String {
    for (unit, size) in [("d", 86_400), ("h", 3_600), ("m", 60)] {
        if secs >= size && secs.is_multiple_of(size) {
            return format!("{}{unit}", secs / size);
        }
    }
    format!("{secs}s")
}

/// `omo op expire` — fold the oldest operations into the log's checkpoint
/// (ADR-0029), under the repository lock.
fn cmd_op_expire(
    repo: Option<PathBuf>,
    keep: Option<u64>,
    before: Option<u64>,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    // Read under the same lock the bridge holds while it saves its agreement
    // point, so a first bridge run cannot slip in between.
    let mut floor = u64::MAX;
    let stats = OpLog::mutate_locked(&repo, |log| {
        floor = git_bridge::expiry_floor(&repo)
            .map_err(|e| omoplata_work::WorkError::Decode(format!("{e:#}")))?;
        let target = match (keep, before) {
            (Some(n), _) => log.next_seq().saturating_sub(n),
            (None, Some(seq)) => seq,
            (None, None) => log.first_seq(),
        };
        Ok(log.expire(target, floor))
    })?;
    if stats.folded == 0 {
        println!("nothing to expire: the horizon stays at #{}", stats.to);
    } else {
        println!(
            "folded {} operation(s) into the checkpoint: horizon #{} -> #{}, \
             kept the authoring base of {} change(s)",
            stats.folded, stats.from, stats.to, stats.authored
        );
    }
    if floor < u64::MAX {
        eprintln!("note: a git bridge holds the horizon at or below #{floor}");
    }
    Ok(())
}

/// `"<stored> stored, <raw> uncompressed (<pct>%)"` for `omo repack`.
fn pack_size_line(stored: u64, raw: u64) -> String {
    let pct = if raw == 0 {
        100
    } else {
        stored.saturating_mul(100).div_ceil(raw)
    };
    format!(
        "{} stored, {} uncompressed ({pct}%)",
        human_bytes(stored),
        human_bytes(raw)
    )
}

/// Bytes in the largest binary unit that keeps the number at least 1.
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn cmd_cat(repo: Option<PathBuf>, id: String) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let oid: ObjectId = match id.parse() {
        Ok(oid) => oid,
        // A git oid (or unique prefix) of an imported object resolves through
        // the persisted id map (#32).
        Err(_) => git_bridge::load_map(&omoplata_git::GitMap::path_in(&repo))?
            .get_by_prefix(&id)
            .map(|(_, entry)| entry.omo.clone())
            .with_context(|| {
                format!("invalid object id: {id} (not an omo id or an imported git oid)")
            })?,
    };
    match repo.read_object(&oid)? {
        Object::Blob(b) => {
            use std::io::Write as _;
            std::io::stdout()
                .write_all(b.bytes())
                .context("writing to stdout")?;
        }
        Object::Conflict(term) => print!("{}", term.render()),
        Object::Tree(t) => {
            for e in t.entries() {
                println!("{} {} {}", e.kind.as_str(), e.id, e.name);
            }
        }
    }
    Ok(())
}

/// `omo git verify <path>` — run the I9 round-trip gate over a git repo.
///
/// `<path>` may be a worktree root (e.g. `path/to/repo`) or a git directory
/// (e.g. `path/to/repo/.git`); the gate auto-descends into `.git` as needed.
///
/// On success prints per-type counts and `round-trip gate: PASS` (exit 0). A
/// genuine round-trip failure prints the failing object to stderr and
/// `round-trip gate: FAIL` (exit 1). Pointing at a non-repository or an empty
/// repository is **not** a PASS: it exits non-zero with a clear error and never
/// prints `PASS` (the I9 gate reports PASS only when ≥1 object was checked).
fn cmd_git_verify(git_dir: PathBuf) -> anyhow::Result<i32> {
    match verify_repo(&git_dir) {
        Ok(report) => {
            println!("blobs:   {}", report.blobs);
            println!("trees:   {}", report.trees);
            println!("commits: {}", report.commits);
            println!("tags:    {}", report.tags);
            println!("total:   {}", report.total());
            if report.packfiles > 0 {
                // Packed objects are decoded and gated exactly like loose ones;
                // report how many packs the counts were drawn from.
                println!(
                    "note: {} packfile(s) decoded and included in the counts above",
                    report.packfiles
                );
            }
            println!("round-trip gate: PASS");
            stats::record_round_trip(Ok(report.total()));
            Ok(0)
        }
        // Not-a-repository / empty-repository is a refusal, not a gate failure:
        // there was nothing to round-trip, so we must NOT print `PASS`. Surface
        // it as a clear error and a non-zero exit rather than a green verdict.
        Err(e @ (GitError::NotARepository(_) | GitError::EmptyRepository(_))) => Err(e.into()),
        Err(e) => {
            eprintln!("failing object: {e}");
            println!("round-trip gate: FAIL");
            stats::record_error(Path::new("."), &e.into());
            Ok(1)
        }
    }
}

/// `omo git import <git-dir> [--repo <dir>]` — walk the commit graph and import.
///
/// Enforces I9 (the gate runs first inside `import_repo`), walks the commit DAG
/// from refs, and imports every reachable object, printing the per-type counts
/// and the number of git→omoplata oid mappings.
fn cmd_git_import(
    git_dir: PathBuf,
    repo: Option<PathBuf>,
    trunk: &str,
    merge: bool,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let import = import_repo(&git_dir, &repo)?;
    println!("imported commits: {}", import.commits);
    println!("imported tags:    {}", import.tags);
    println!("imported trees:   {}", import.trees);
    println!("imported blobs:   {}", import.blobs);
    println!("refs walked:      {}", import.refs.len());
    println!("git -> omoplata mappings: {}", import.mapping_count());
    print_shallow(&import);
    check_import(&repo, &import)?;
    let record = git_bridge::record_import(&repo, &import, trunk, merge)?;
    Ok(print_import_record(&record))
}

/// Check that every imported ref's tree holds what git has, before anything is
/// built on it (ADR-0036).
pub(crate) fn check_import(
    repo: &Repository,
    import: &omoplata_git::GitImport,
) -> anyhow::Result<()> {
    let tips: BTreeSet<_> = import
        .refs
        .iter()
        .filter_map(|(_, oid)| import.peel_to_commit(*oid))
        .collect();
    let pairs = tips
        .into_iter()
        .filter_map(|commit| Some((commit, import.omo_id_of_commit(commit)?.clone())));
    stats::check_commits(repo, "git import", pairs, |id| {
        Ok(import.git_objects.get(&id).cloned())
    })?;
    Ok(())
}

/// Report shallow boundary commits imported as roots (#30).
fn print_shallow(import: &omoplata_git::GitImport) {
    if !import.shallow.is_empty() {
        println!(
            "shallow boundary: {} commit(s) imported as roots (their parents are not in this \
             clone; `git fetch --unshallow` imports the full history)",
            import.shallow.len()
        );
    }
}

/// Report what an import recorded in the working model (#32), returning the
/// exit code: 1 when a `--merge` conflicted (ADR-0011, ADR-0014), else 0.
fn print_import_record(record: &git_bridge::ImportRecord) -> i32 {
    println!("op-log entries:   {}", record.ops);
    println!(
        "id map entries:   {} (see `omo git id <git-oid>`)",
        record.map_entries
    );
    const SHOWN: usize = 10;
    for (omo_ref, _, commit, omo) in record.refs.iter().take(SHOWN) {
        println!("  {omo_ref} {omo} (git {})", short(&commit.hex()));
    }
    if record.refs.len() > SHOWN {
        println!(
            "  … and {} more git/* ref(s) (see `omo ref list`)",
            record.refs.len() - SHOWN
        );
    }
    match &record.trunk {
        git_bridge::TrunkOutcome::Seeded { git_ref, commit } => println!(
            "trunk: seeded from {git_ref} (git {}); start a workspace on it with \
             `omo workspace add <name> <dir> --from trunk`",
            short(&commit.hex())
        ),
        git_bridge::TrunkOutcome::Advanced { git_ref, commit } => println!(
            "trunk: fast-forwarded to {git_ref} (git {})",
            short(&commit.hex())
        ),
        git_bridge::TrunkOutcome::KindsRestored { git_ref, commit } => println!(
            "trunk: re-recorded from {git_ref} (git {}) with its executable bits and symlinks",
            short(&commit.hex())
        ),
        git_bridge::TrunkOutcome::Unchanged => println!("trunk: already at the imported tip"),
        git_bridge::TrunkOutcome::Merged {
            git_ref,
            commit,
            base,
            from_git,
            merged,
        } => println!(
            "trunk: merged {git_ref} (git {}) over base {}: {from_git} path(s) from git, \
             {merged} merged through the kernel gate; run `omo git bridge` to write the merge \
             commit",
            short(&commit.hex()),
            short(&base.hex())
        ),
        git_bridge::TrunkOutcome::Conflicted {
            git_ref,
            commit,
            base,
            conflicts,
        } => {
            println!(
                "trunk: not moved (merging {git_ref} (git {}) over base {} conflicts in {} \
                 path(s); merge the bridged branch in git instead)",
                short(&commit.hex()),
                short(&base.hex()),
                conflicts.len()
            );
            for (path, kind) in conflicts {
                println!("  conflict ({kind}): {path}");
            }
            return 1;
        }
        git_bridge::TrunkOutcome::Kept(reason) => println!("trunk: not moved ({reason})"),
    }
    exit::OK
}

/// `omo git bridge <git-dir>` — write omo landings into git as commits (#34).
fn cmd_git_bridge(
    git_dir: PathBuf,
    repo: Option<PathBuf>,
    queue: &str,
    branch: Option<String>,
    author: Option<&str>,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let branch = branch.unwrap_or_else(|| format!("omo/{queue}"));
    let signature = git_bridge::signature(author)?;
    let report = git_bridge::bridge(&repo, &git_dir, queue, &branch, &signature)?;
    for (commit, tree, subject) in &report.commits {
        println!(
            "{} {subject}  (omo {})",
            short(&commit.hex()),
            short_omo(tree)
        );
    }
    let written = report
        .commits
        .iter()
        .map(|(commit, tree, _)| Ok((*commit, tree.parse()?)))
        .collect::<anyhow::Result<Vec<(_, ObjectId)>>>()?;
    let mut src = omoplata_git::GitObjectSource::new(&omoplata_git::resolve_git_dir(&git_dir)?);
    stats::check_commits(&repo, "bridge", written, |id| src.get(id))?;
    match report.tip {
        Some(tip) if report.commits.is_empty() && report.moved => println!(
            "{}: moved to {} (nothing new landed on {queue}; the branch had not caught up)",
            report.branch,
            short(&tip.hex())
        ),
        Some(tip) if report.commits.is_empty() => println!(
            "{}: up to date at {} (nothing landed on {queue} since the last bridge)",
            report.branch,
            short(&tip.hex())
        ),
        Some(tip) => println!(
            "bridged {} commit(s) to {} at {} ({} git object(s) written, {} reused)",
            report.commits.len(),
            report.branch,
            short(&tip.hex()),
            report.stats.written,
            report.stats.reused
        ),
        None => println!("nothing to bridge: {queue} has no landed state yet"),
    }
    Ok(())
}

/// A short form of an omo id for display: `sha256:` plus 12 hex characters.
fn short_omo(id: &str) -> String {
    match id.split_once(':') {
        Some((alg, hex)) => format!("{alg}:{}", hex.get(..12).unwrap_or(hex)),
        None => id.to_owned(),
    }
}

/// `omo git id <oid>` — the omo id of an imported or bridged git object (#32).
fn cmd_git_id(repo: Option<PathBuf>, oid: &str) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let map = git_bridge::load_map(&omoplata_git::GitMap::path_in(&repo))?;
    let (git, entry) = map.get_by_prefix(oid).with_context(|| {
        format!("no unique imported git object matches {oid:?} (import with `omo git import`)")
    })?;
    println!("{} {} {}", entry.omo, entry.kind, git.hex());
    Ok(())
}

/// `omo git log <git-dir>` — print the imported commit graph newest-first.
///
/// Each line is `<short-oid> <subject>  (parents: <short-oids>)`. The graph is
/// walked from refs via `import_repo` into a throwaway store.
fn cmd_git_log(git_dir: PathBuf) -> anyhow::Result<()> {
    let scratch = tempfile::tempdir().context("creating a scratch omoplata store")?;
    let repo = Repository::init(scratch.path()).context("initializing scratch store")?;
    let import = import_repo(&git_dir, &repo)?;
    for oid in import.commit_log() {
        let Some(commit) = import.commit_dag.get(&oid) else {
            continue;
        };
        let parents = commit
            .parents
            .iter()
            .map(|p| short(&p.hex()))
            .collect::<Vec<_>>()
            .join(" ");
        println!(
            "{} {}  (parents: {})",
            short(&oid.hex()),
            commit.subject(),
            if parents.is_empty() { "-" } else { &parents }
        );
    }
    Ok(())
}

/// `omo git export <git-dir> <out-dir>` — import then exact-mode export.
///
/// Imports the git repo (walking the commit graph), writes every object back out
/// as a loose object under `<out-dir>` plus its refs, then runs the repo-level
/// round-trip gate. Prints `exported <N> objects; round-trip vs source:
/// PASS/FAIL` and exits non-zero on FAIL.
fn cmd_git_export(git_dir: PathBuf, out_dir: PathBuf) -> anyhow::Result<i32> {
    let scratch = tempfile::tempdir().context("creating a scratch omoplata store")?;
    let repo = Repository::init(scratch.path()).context("initializing scratch store")?;
    let import = import_repo(&git_dir, &repo)?;
    let export = export_repo(&import, &out_dir)?;
    let matches = export_matches_source(&git_dir, &out_dir)?;
    let verdict = if matches { "PASS" } else { "FAIL" };
    println!(
        "exported {} objects; round-trip vs source: {verdict}",
        export.objects
    );
    stats::record_round_trip(if matches {
        Ok(export.objects)
    } else {
        Err(format!(
            "the git export of {} does not hold the same objects",
            git_dir.display()
        ))
    });
    Ok(i32::from(!matches))
}

/// `omo git fetch <repo-url-or-path> [--repo <dir>]` — clone over the wire.
///
/// Speaks the git wire protocol (pkt-line + `upload-pack`) over the local
/// transport against the source repository, importing the received packfile into
/// the destination omoplata repo. Prints the advertised refs, the number of
/// packfile bytes received, and the imported per-type counts.
fn cmd_git_fetch(repo_url: String, repo: Option<PathBuf>, merge: bool) -> anyhow::Result<i32> {
    let dest = Repository::open(resolve(repo)?)?;
    let fetch =
        fetch_local(&repo_url, &dest).with_context(|| format!("wire fetch from {repo_url}"))?;

    println!("advertised refs ({}):", fetch.refs.len());
    for (name, oid) in &fetch.refs {
        println!("  {} {}", short(&oid.hex()), name);
    }
    println!("packfile bytes received: {}", fetch.pack_bytes);
    println!("imported commits: {}", fetch.import.commits);
    println!("imported tags:    {}", fetch.import.tags);
    println!("imported trees:   {}", fetch.import.trees);
    println!("imported blobs:   {}", fetch.import.blobs);
    println!("git -> omoplata mappings: {}", fetch.import.mapping_count());
    print_shallow(&fetch.import);
    check_import(&dest, &fetch.import)?;
    let record = git_bridge::record_import(&dest, &fetch.import, "HEAD", merge)?;
    Ok(print_import_record(&record))
}

/// `omo git push <repo-url-or-path> <refspec>… [--from <git-dir>] [--force]`
/// — push git refs over the wire (`receive-pack`, ADR-0005).
///
/// Prints one line per refspec — `<old>..<new> <ref>` for an update,
/// `[new] <ref>`, `[deleted] <ref>`, `= <ref> (up to date)`, or
/// `! <ref> (<reason>)` — then the packfile size. Exits 1 if any ref was
/// rejected.
fn cmd_git_push(
    repo_url: &str,
    refspecs: &[String],
    from: Option<PathBuf>,
    force: bool,
) -> anyhow::Result<i32> {
    let from = from.unwrap_or_else(|| PathBuf::from("."));
    let git_dir = omoplata_git::resolve_git_dir(&from)?;
    let local = omoplata_git::read_refs(&git_dir)?;
    let mut updates = Vec::with_capacity(refspecs.len());
    for spec in refspecs {
        let parsed: omoplata_git::Refspec = spec.parse()?;
        let (src_ref, new) = match parsed.src.as_deref() {
            Some(src) => {
                let (name, oid) = omoplata_git::resolve_src(&local, src).with_context(|| {
                    format!(
                        "{src:?} is not a ref or a 40-hex oid in {}",
                        git_dir.display()
                    )
                })?;
                (name, Some(oid))
            }
            None => (None, None),
        };
        let dst = omoplata_git::full_dst(parsed.dst.as_deref(), src_ref.as_deref())
            .with_context(|| format!("{spec:?}: name the destination ref, e.g. {spec}:main"))?;
        updates.push(omoplata_git::RefUpdate {
            dst,
            new,
            force: force || parsed.force,
        });
    }
    let mut src = omoplata_git::GitObjectSource::new(&git_dir);
    let pushed = omoplata_git::push_local(repo_url, &mut src, &updates)
        .with_context(|| format!("wire push to {repo_url}"))?;
    for r in &pushed.refs {
        let line = match (&r.status, r.old, r.new) {
            (omoplata_git::RefStatus::Rejected(why), ..) => format!("! {} ({why})", r.dst),
            (omoplata_git::RefStatus::UpToDate, ..) => format!("= {} (up to date)", r.dst),
            (omoplata_git::RefStatus::Updated, None, _) => format!("[new] {}", r.dst),
            (omoplata_git::RefStatus::Updated, Some(_), None) => format!("[deleted] {}", r.dst),
            (omoplata_git::RefStatus::Updated, Some(old), Some(new)) => {
                format!("{}..{} {}", short(&old.hex()), short(&new.hex()), r.dst)
            }
        };
        println!("{line}");
    }
    println!(
        "packfile: {} object(s), {} byte(s)",
        pushed.objects, pushed.pack_bytes
    );
    Ok(i32::from(pushed.any_rejected()))
}

/// The conventional 7-character short form of a 40-hex oid.
fn short(hex: &str) -> String {
    hex.chars().take(7).collect()
}

/// Read a file into a [`Doc`], preserving its contents faithfully.
fn read_doc(path: &Path) -> anyhow::Result<Doc> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Doc::from_str(&text))
}

fn cmd_merge(base: PathBuf, left: PathBuf, right: PathBuf) -> anyhow::Result<i32> {
    let base_doc = read_doc(&base)?;
    let left_doc = read_doc(&left)?;
    let right_doc = read_doc(&right)?;
    let result = merge3(&base_doc, &left_doc, &right_doc);

    // The merged document already renders conflicts with markers (the human
    // view); the structured `result.conflicts` are the source of truth.
    print!("{}", result.merged);

    if result.is_clean() {
        Ok(0)
    } else {
        let n = result.conflicts.len();
        eprintln!("{n} conflict(s)");
        Ok(1)
    }
}

/// `omo merge-file <base> <left> <right>` — Tier-2 driver merge behind the
/// trusted kernel (§4, §3 P1, §6 I8).
///
/// The driver is chosen from the base path's extension: `.rs` uses the Rust
/// structural driver, everything else the line fallback. The driver is an
/// **untrusted proposer**: its clean result goes through the admission gate
/// ([`omoplata_drivers::gate`]). The kernel admits it when the driver's merge
/// certificate verifies (every input byte accounted for, every unit merged
/// admissibly, order kept) or when it equals the kernel's own witnessed line
/// merge. Otherwise the kernel's own clean line merge replaces it, or, when the
/// kernel has none, the merge is **downgraded to a conflict**. The same gate
/// guards `omo land`, `omo push` and `omo reconcile`.
///
/// The merged output goes to stdout; the `<driver> merge: N conflict(s)` summary
/// and the kernel verdict go to stderr. Exit 0 only when the merge is clean
/// *and* kernel-admitted; a driver conflict or a kernel downgrade exits 1, and
/// an admitted merge carrying conflict values from its inputs exits 3.
///
/// # Dynamic validation (P9)
///
/// When `validate` is `Some(cmd)`, kernel admission is treated as **provisional
/// pending dynamic validation** (§4: "Acceptance is provisional pending dynamic
/// validation (P9)"). A clean, kernel-admitted merge is materialized to a temp
/// file and `cmd` is run against it. The verdict (validator exit status) is fed
/// through [`dynamic_validate`]: a **pass** accepts the merge (`dynamic
/// validation PASSED`, exit 0); a **fail** demotes it to a Tier-3 semantic
/// conflict (`dynamic validation FAILED: demoted to semantic conflict
/// (<reason>)`, exit non-zero), printing the semantic-conflict view rather than
/// the merged doc. The validator is **never** run when the merge already
/// conflicted (driver conflict or kernel downgrade) — there is nothing
/// provisional to validate. Without `--validate`, behavior is exactly as before.
fn cmd_merge_file(
    base: PathBuf,
    left: PathBuf,
    right: PathBuf,
    validate: Option<String>,
) -> anyhow::Result<i32> {
    let base_text =
        std::fs::read_to_string(&base).with_context(|| format!("reading {}", base.display()))?;
    let left_text =
        std::fs::read_to_string(&left).with_context(|| format!("reading {}", left.display()))?;
    let right_text =
        std::fs::read_to_string(&right).with_context(|| format!("reading {}", right.display()))?;

    let path = base.to_string_lossy();
    let input = MergeInput {
        base: &base_text,
        left: &left_text,
        right: &right_text,
        path: &path,
    };
    let gated = omoplata_drivers::admitted_merge(&input)?;
    let out = &gated.output;
    let n = out.conflicts.len();
    let k = out.carried.len();

    // A driver conflict is already honest; report and exit non-zero. Nothing
    // provisional to validate — the validator is not run (P9).
    if gated.verdict == Verdict::DriverConflict {
        print!("{}", out.merged);
        if k == 0 {
            eprintln!("{} merge: {n} conflict(s)", out.driver);
        } else {
            eprintln!("{} merge: {n} conflict(s), {k} carried forward", out.driver);
        }
        return Ok(1);
    }

    eprintln!("{} merge: 0 conflict(s)", gated.proposer);
    match &gated.verdict {
        Verdict::Admitted(Evidence::Certificate { units }) => {
            eprintln!("kernel: admitted (merge certificate: {units} units)");
        }
        Verdict::Admitted(Evidence::Witness(witness)) => {
            eprintln!(
                "kernel: admitted (commutation witness: {} hunks p, {} hunks q)",
                witness.p.hunks().len(),
                witness.q.hunks().len()
            );
        }
        Verdict::Replaced { reason } => {
            eprintln!(
                "kernel: {} proposal not admitted ({reason}); using the kernel's own line merge",
                gated.proposer
            );
        }
        Verdict::Downgraded { reason } => {
            // A kernel downgrade is already a conflict — nothing provisional to
            // validate (P9). Report and exit non-zero, validator not run.
            print!("{}", out.merged);
            eprintln!(
                "kernel: downgraded to conflict ({} proposal not independently witnessed: {reason})",
                gated.proposer
            );
            return Ok(1);
        }
        Verdict::DriverConflict => {}
    }

    // No NEW conflicts, but conflict values from the inputs rode through
    // (§5.4, P3: "rebase maps over conflicts"). The merge is admitted — the
    // rest of the file integrated and the kernel checked it — but the output is
    // not a candidate final document, so the validator is not run. Exit 3
    // distinguishes "landable, carrying unresolved values" from success (0),
    // fresh conflict (1) and usage/runtime errors (2); `omo conflicts` lists
    // the values.
    if k > 0 {
        print!("{}", out.merged);
        eprintln!(
            "{} merge: 0 new conflict(s), {k} carried forward (values ride through; resolve later)",
            out.driver
        );
        return Ok(exit::CARRIED);
    }

    // The merge is clean and kernel-admitted — but that admission is only
    // *provisional* (§3 P9). If a dynamic validator is configured, run it and
    // let a failure demote the merge to a Tier-3 semantic conflict (P9/I12).
    match validate {
        None => {
            print!("{}", out.merged);
            Ok(0)
        }
        Some(cmd) => {
            let passed = run_validator(&cmd, &out.merged)?;
            let reason = format!("validator `{cmd}` exited non-zero");
            let verdict = validate_admitted(
                &Doc::from_str(&base_text),
                &Doc::from_str(&left_text),
                &Doc::from_str(&right_text),
                Doc::from_str(&out.merged),
                passed,
                &reason,
            );
            match verdict {
                Validated::Accepted(result) => {
                    print!("{result}");
                    eprintln!("dynamic validation PASSED");
                    Ok(0)
                }
                Validated::Demoted { conflict, reason } => {
                    print!("{}", render_semantic_conflict(&conflict));
                    eprintln!("dynamic validation FAILED: demoted to semantic conflict ({reason})");
                    Ok(1)
                }
            }
        }
    }
}

/// Run a configured dynamic validator against `merged`, returning whether it
/// passed (exited zero) — the P9 verdict.
///
/// The merged output is written to a temporary file, then `cmd` is run as a
/// shell command (`sh -c`). A `{}` placeholder in `cmd` is substituted with the
/// temp file path; if there is no placeholder, the path is appended (single-
/// quoted) as the last argument. The temp file lives until this function
/// returns, i.e. across the validator run.
fn run_validator(cmd: &str, merged: &str) -> anyhow::Result<bool> {
    use std::io::Write as _;
    let mut tmp = tempfile::NamedTempFile::new()
        .context("creating a temp file to materialize the merged output for validation")?;
    tmp.write_all(merged.as_bytes())
        .context("writing merged output to the validation temp file")?;
    tmp.flush().context("flushing the validation temp file")?;

    let file_path = tmp.path().to_string_lossy().into_owned();
    let shell_cmd = if cmd.contains("{}") {
        cmd.replace("{}", &file_path)
    } else {
        // No placeholder: append the path as the last argument. Single-quote it
        // so paths with spaces survive the shell (temp paths won't contain `'`).
        format!("{cmd} '{file_path}'")
    };

    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(&shell_cmd)
        .status()
        .with_context(|| format!("running dynamic validator: {shell_cmd}"))?;
    Ok(status.success())
}

/// Render a demoted Tier-3 semantic conflict for display (§4 Tier-3).
///
/// A diff3-style view showing both sides' intent and the common base — enough to
/// resolve, without pretending the merge succeeded. The structured [`Conflict`]
/// value remains the source of truth; this is only the human view.
fn render_semantic_conflict(conflict: &Conflict) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push("<<<<<<< left".to_owned());
    lines.extend(conflict.left.iter().cloned());
    lines.push("||||||| base".to_owned());
    lines.extend(conflict.base.iter().cloned());
    lines.push("=======".to_owned());
    lines.extend(conflict.right.iter().cloned());
    lines.push(">>>>>>> right".to_owned());
    // Trailing newline so the block reads cleanly on a terminal.
    format!("{}\n", lines.join("\n"))
}

/// `omo admit <base> <left> <right>` — trusted kernel admission (§3 P1, §6 I8).
///
/// Runs `kernel::admit` directly on the three files — no proposer involved. On
/// admission, prints the merged document to stdout and the commutation-witness
/// summary to stderr (exit 0). On conflict, prints the merged-with-markers view
/// to stdout and the conflict summary to stderr (exit non-zero). These are the
/// only two outcomes — the "no silent wrong answers" guarantee (I8).
fn cmd_admit(base: PathBuf, left: PathBuf, right: PathBuf) -> anyhow::Result<i32> {
    let base_doc = read_doc(&base)?;
    let left_doc = read_doc(&left)?;
    let right_doc = read_doc(&right)?;

    match kernel::admit(&base_doc, &left_doc, &right_doc) {
        Admission::Merged { result, witness } => {
            print!("{result}");
            eprintln!(
                "admitted: commutation witness (support: {} hunks p, {} hunks q)",
                witness.p.hunks().len(),
                witness.q.hunks().len()
            );
            Ok(0)
        }
        Admission::Conflict(conflicts) => {
            // Render the merged-with-markers human view from merge3 (the same
            // conflict values the kernel returned, shown with markers).
            let view = merge3(&base_doc, &left_doc, &right_doc);
            print!("{}", view.merged);
            eprintln!("conflict: {} region(s)", conflicts.len());
            Ok(1)
        }
    }
}

/// `omo rebase <base> <mine> <onto>` — auto-rebase over conflict values
/// (§5.4, §3 P3, invariant I4).
///
/// Replays my change (`base` → `mine`) on top of `onto`. A clean rebase prints
/// the merged document and `rebase: clean` to stderr (exit 0). A rebase with
/// overlaps carries the conflicts forward as values: the document is printed with
/// `<<<<<<< mine / ======= / >>>>>>> onto` marker blocks (the structured conflicts
/// remain the source of truth), `rebase: <k> conflict(s) carried` goes to stderr,
/// and the exit code is non-zero — the rebase never errors on a conflict.
fn cmd_rebase(base: PathBuf, mine: PathBuf, onto: PathBuf) -> anyhow::Result<i32> {
    let base_doc = read_doc(&base)?;
    let mine_doc = read_doc(&mine)?;
    let onto_doc = read_doc(&onto)?;

    let rebased = rebase(&base_doc, &mine_doc, &onto_doc);
    // The result already renders conflicts with mine/onto markers (the human
    // view); the structured `rebased.conflicts` are the source of truth.
    print!("{}", rebased.result);

    if rebased.clean {
        eprintln!("rebase: clean");
        Ok(0)
    } else {
        let k = rebased.conflicts.len();
        eprintln!("rebase: {k} conflict(s) carried");
        Ok(1)
    }
}

/// Store a file's bytes as a blob and return the commit id (== object id).
fn store_file_blob(repo: &Repository, path: &Path) -> anyhow::Result<CommitId> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let id = repo.write_blob(bytes)?;
    Ok(CommitId::new(id.to_string()))
}

/// Read a stored blob back as UTF-8 text (the content-addressed round trip).
fn read_blob_text(repo: &Repository, commit: &CommitId) -> anyhow::Result<String> {
    let id: ObjectId = commit
        .as_str()
        .parse()
        .with_context(|| format!("malformed commit id {commit}"))?;
    match repo.read_object(&id)? {
        Object::Blob(b) => {
            Ok(String::from_utf8(b.bytes().to_vec()).context("rebased content is not UTF-8")?)
        }
        other => anyhow::bail!("expected a blob for {commit}, got {other:?}"),
    }
}

/// `omo autorebase <base> <mine> <onto>` — the R4 loop end to end (§5.3/§5.4/§5.6).
fn cmd_autorebase(
    repo: Option<PathBuf>,
    base: PathBuf,
    mine: PathBuf,
    onto: PathBuf,
    change: Option<String>,
) -> anyhow::Result<i32> {
    // Require an initialized repository (this is content-on-a-base in the store).
    let repo = Repository::open(resolve(repo)?)?;

    // Hold the exclusive advisory lock across the whole load -> mutate -> save
    // critical section (ADR-0008) so a concurrent writer's op-log update is not
    // lost. Released when `_guard` drops at the end of this function.
    let _guard = repo.lock()?;

    // Store the three inputs as blobs; a commit id is the blob's object id.
    let base_commit = store_file_blob(&repo, &base)?;
    let old_tip = store_file_blob(&repo, &mine)?;
    let onto_commit = store_file_blob(&repo, &onto)?;

    let change_id = ChangeId::new(change.unwrap_or_else(|| "change".to_owned()));

    // Continue the persisted, bi-temporal op log.
    let path = oplog_path(&repo);
    let log = OpLog::load(&path)?;
    let mut engine = RebaseEngine::with_log(repo.clone(), log);

    // Anchor the change's ref at its pre-rebase tip on first sight, so undo can
    // later restore it and `refs_at` reports the pre-rebase tip (bi-temporal).
    if !engine.log().refs_now().contains_key(change_id.as_str()) {
        engine
            .log_mut()
            .set_ref(change_id.to_string(), Some(old_tip.clone()), None);
    }

    let outcome = engine.auto_rebase(&change_id, &base_commit, &old_tip, &onto_commit)?;

    // The op-log entry summary (the Rebase we just appended).
    let entry = engine
        .log()
        .operations()
        .last()
        .map(|op| format!("#{} {}", op.seq, op.kind.summary()));

    // Persist the op log so `omo op log` shows the Rebase entry afterward.
    engine.log().save(&path)?;

    // The rebased content, read back from the store (markers included).
    let text = read_blob_text(&repo, &outcome.new_tip)?;
    print!("{text}");

    eprintln!("autorebase: new tip {}", outcome.new_tip);
    if outcome.clean {
        eprintln!("autorebase: clean");
    } else {
        eprintln!(
            "autorebase: {} conflict(s) carried",
            outcome.conflicts.len()
        );
    }
    if let Some(entry) = entry {
        eprintln!("op-log: {entry}");
    }

    Ok(i32::from(!outcome.clean))
}

/// The 1-based line number containing byte offset `at` in `source`.
fn line_of(source: &str, at: usize) -> usize {
    // One plus the number of newlines strictly before `at`.
    1 + source.as_bytes()[..at.min(source.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}

/// `omo defs <file.rs>` — list definitions as `<kind> <path> (lines A-B)`.
fn cmd_defs(file: PathBuf) -> anyhow::Result<()> {
    let source =
        std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let defs = extract_definitions(&source)?;
    for def in &defs {
        let start = line_of(&source, def.byte_range.start);
        let end = line_of(
            &source,
            def.byte_range
                .end
                .saturating_sub(1)
                .max(def.byte_range.start),
        );
        println!("{} {} (lines {start}-{end})", def.kind.label(), def.path);
    }
    Ok(())
}

/// `omo track <old.rs> <new.rs>` — print the definition match report.
fn cmd_track(old: PathBuf, new: PathBuf) -> anyhow::Result<()> {
    let old_src =
        std::fs::read_to_string(&old).with_context(|| format!("reading {}", old.display()))?;
    let new_src =
        std::fs::read_to_string(&new).with_context(|| format!("reading {}", new.display()))?;
    let old_defs = extract_definitions(&old_src)?;
    let new_defs = extract_definitions(&new_src)?;

    let describe = |d: &Definition| format!("{} ({})", d.path, d.kind.label());

    for m in match_definitions(&old_defs, &new_defs) {
        // Each status carries the side indices its meaning implies; a match that
        // does not is a matcher bug, so we skip it rather than emit a misleading
        // line or panic in a production path.
        let line = match (m.status, m.old, m.new) {
            (MatchStatus::Renamed, Some(o), Some(n)) => {
                let o = &old_defs[o];
                let n = &new_defs[n];
                format!("renamed {} -> {} ({})", o.path, n.path, n.kind.label())
            }
            (MatchStatus::Modified, _, Some(n)) => {
                format!("modified {}", describe(&new_defs[n]))
            }
            (MatchStatus::Unchanged, _, Some(n)) => {
                format!("unchanged {}", describe(&new_defs[n]))
            }
            (MatchStatus::Added, _, Some(n)) => {
                format!("added {}", describe(&new_defs[n]))
            }
            (MatchStatus::Deleted, Some(o), _) => {
                format!("deleted {}", describe(&old_defs[o]))
            }
            _ => continue,
        };
        println!("{line}");
    }
    Ok(())
}

/// Build a combined corpus of embedded definitions across `files`, together
/// with a parallel `<file>:<defpath>` label for each entry.
///
/// The embedder is a deterministic local stand-in; see
/// `docs/adr/0006-semantic-embeddings.md`.
fn embed_corpus<E: Embedder + ?Sized>(
    embedder: &E,
    files: &[PathBuf],
) -> anyhow::Result<(Vec<Embedded<Definition>>, Vec<String>)> {
    let mut corpus: Vec<Embedded<Definition>> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    for file in files {
        let source =
            std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let label_prefix = file.display();
        for entry in embed_definitions(embedder, &source)? {
            labels.push(format!("{label_prefix}:{}", entry.item.path));
            corpus.push(entry);
        }
    }
    Ok((corpus, labels))
}

/// Resolve which embedder to use for `omo dup`/`omo similar` given the
/// `--real-embeddings` flag, and run `f` with it.
///
/// When `real` is set and the binary was built with `--features fastembed` and
/// the model loads, this uses the real `FastEmbedder`; if the model cannot be
/// loaded (or the binary was built without the feature), it prints a clear note
/// to stderr and falls back to the deterministic [`HashingEmbedder`]. When
/// `real` is unset the behavior is identical to before: the hashing stand-in.
///
/// `f` is generic over the embedder so both branches share the same downstream
/// logic — the design's model-agnostic consumers (§5.7).
fn with_embedder<F>(real: bool, f: F) -> anyhow::Result<()>
where
    F: FnOnce(&dyn Embedder) -> anyhow::Result<()>,
{
    if real {
        #[cfg(feature = "fastembed")]
        {
            match omoplata_sem::FastEmbedder::try_new() {
                Ok(embedder) => {
                    eprintln!("using real embeddings (all-MiniLM-L6-v2, 384-dim)");
                    return f(&embedder);
                }
                Err(e) => {
                    eprintln!(
                        "note: real embedding model unavailable ({e}); \
                         using the deterministic hashing stand-in"
                    );
                }
            }
        }
        #[cfg(not(feature = "fastembed"))]
        {
            eprintln!(
                "note: this binary was built without `--features fastembed`; \
                 using the deterministic hashing stand-in. Rebuild with \
                 `cargo build --features fastembed` for real embeddings."
            );
        }
    }
    // NOTE (stand-in model): deterministic hashing embedder standing in for a
    // real transformer model behind the `Embedder` trait (ADR-0006).
    let embedder = HashingEmbedder::default();
    f(&embedder)
}

/// `omo dup [file.rs]...` — flag likely duplicate definitions across active workspaces or specified files (§5.7).
fn cmd_dup(
    repo: Option<PathBuf>,
    files: Vec<PathBuf>,
    threshold: f32,
    real: bool,
) -> anyhow::Result<()> {
    with_embedder(real, |embedder| {
        let (corpus, labels, work) = if files.is_empty() {
            let root = resolve(repo)?;
            let repo_obj = Repository::open(&root)?;
            let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo_obj))?;
            let mut corpus = Vec::new();
            let mut labels = Vec::new();
            let mut sides = Vec::new();

            for ws in reg.workspaces() {
                let embedded_items = embed_workspace_dir(embedder, Some(&ws.name), &ws.working_dir)
                    .with_context(|| format!("failed to scan workspace {}", ws.name))?;
                for item in embedded_items {
                    let label = format!(
                        "workspace {} ({}:{})",
                        ws.name,
                        item.item.file_path.display(),
                        item.item.def.name
                    );
                    sides.push(FlagSide {
                        change: ws.change.to_string(),
                        path: item.item.file_path.display().to_string(),
                        definition: item.item.def.path.clone(),
                    });
                    corpus.push(Embedded {
                        item: item.item.def,
                        vector: item.vector,
                    });
                    labels.push(label);
                }
            }
            (corpus, labels, Some((repo_obj, sides)))
        } else {
            let (corpus, labels) = embed_corpus(embedder, &files)?;
            (corpus, labels, None)
        };

        let dups = find_duplicates(&corpus, threshold);
        if dups.is_empty() {
            println!("no likely duplicate definitions");
            return Ok(());
        }
        // Only work in flight can be duplicate work, so a scan of named files is
        // not part of the trial (ADR-0036).
        let Some((repo, sides)) = work else {
            for (i, j, score) in dups {
                println!("{score:.2}  {} ~ {}", labels[i], labels[j]);
            }
            return Ok(());
        };
        let mut flags = Vec::with_capacity(dups.len());
        for (i, j, score) in dups {
            let flag = FlagEvent::new(sides[i].clone(), sides[j].clone(), score);
            println!(
                "{score:.2}  {} ~ {}  [{}]",
                labels[i],
                labels[j],
                stats::short(&flag.id)
            );
            flags.push(flag);
        }
        stats::record_flags(&repo, &flags);
        Ok(())
    })
}

/// `omo similar <query> <file.rs>...` — rank definitions by similarity (§5.7).
fn cmd_similar(query: String, files: Vec<PathBuf>, top: usize, real: bool) -> anyhow::Result<()> {
    with_embedder(real, |embedder| {
        let (corpus, labels) = embed_corpus(embedder, &files)?;

        for (idx, score) in search(embedder, &query, &corpus, top) {
            println!("{score:.4} {}", labels[idx]);
        }
        Ok(())
    })
}

#[cfg(test)]
mod switch_target_tests {
    use super::*;

    fn refs(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, CommitId> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), CommitId::new(*v)))
            .collect()
    }

    fn queues(names: &[&str]) -> QueueRegistry {
        let mut reg = QueueRegistry::new();
        for n in names {
            let mut p = QueuePolicy::trunk();
            p.name = (*n).to_owned();
            reg.add(p).unwrap();
        }
        reg
    }

    #[test]
    fn switch_finds_current_and_legacy_trunk_landings() {
        let ws = WorkspaceRegistry::new();
        let r = refs(&[("public/trunk/ws/a", "new"), ("public/ws/b", "old")]);
        let q = queues(&[]);
        let (c, t) = resolve_switch_target(&r, &ws, &q, "ws/a").unwrap();
        assert_eq!((c.as_str(), t.as_str()), ("ws/a", "new"));
        let (c, t) = resolve_switch_target(&r, &ws, &q, "ws/b").unwrap();
        assert_eq!((c.as_str(), t.as_str()), ("ws/b", "old"));
    }

    #[test]
    fn switch_legacy_fallback_checks_ownership() {
        let ws = WorkspaceRegistry::new();
        // `public/trunk/ws/a` is trunk's `ws/a`, not an old-shape `trunk/ws/a`.
        let r = refs(&[("public/trunk/ws/a", "c")]);
        assert!(resolve_switch_target(&r, &ws, &queues(&[]), "trunk/ws/a").is_none());
        // `public/release/x` is release's `x`, not trunk's `release/x`.
        let r = refs(&[("public/release/x", "c")]);
        assert!(resolve_switch_target(&r, &ws, &queues(&["release"]), "release/x").is_none());
    }
}

#[cfg(test)]
mod pack_size_tests {
    use super::*;

    #[test]
    fn human_bytes_picks_a_unit() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(human_bytes(u64::MAX), "16777216.0 TiB");
    }

    #[test]
    fn pack_size_line_reports_the_ratio() {
        assert_eq!(
            pack_size_line(250, 1000),
            "250 B stored, 1000 B uncompressed (25%)"
        );
        assert_eq!(pack_size_line(0, 0), "0 B stored, 0 B uncompressed (100%)");
        // Rounded up, so a nearly incompressible store never reads as smaller.
        assert_eq!(
            pack_size_line(999, 1000),
            "999 B stored, 1000 B uncompressed (100%)"
        );
    }
}
