//! The git ↔ omo working-model bridge (issues #32 and #34, ADR-0012).
//!
//! Import used to stop at the object store: the imported history had no refs,
//! no op-log entries, and no omo id anyone could name, so no workspace could
//! start from it (#32). Export could only echo the imported git objects, so
//! work landed in omo never reached git (#34). This module closes both gaps on
//! top of the working model:
//!
//! * [`record_import`] persists the git ↔ omo id map, records every imported
//!   git ref as a `git/…` omo ref through the op log, and seeds an empty
//!   `trunk` with the imported trunk tip (or fast-forwards a trunk that the
//!   bridge last synchronized). With `--merge`, a trunk that diverged from
//!   git is merged with the imported tip instead (ADR-0014): a gated
//!   three-way merge over the best common ancestor, recorded so the next
//!   bridge run writes it as a two-parent git commit.
//! * [`bridge`] turns each new state of `reconciled/<queue>` in the op log into
//!   a git commit on a git branch (default `refs/heads/omo/<queue>`), parented
//!   on the last bridged commit, and moves the branch only forward.
//!
//! The state that links the two directions lives in
//! `.omoplata/git/bridge/<queue>.json` ([`BridgeState`]): the op-log sequence
//! number, omo tree and git commit of the last point at which omo `trunk` and
//! git agreed. The state machine is modeled and checked in
//! `verus/omoplata_git_bridge_model.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use omoplata_git::{
    check_branch_writable, commit_tree, is_ancestor, resolve_git_dir, update_branch,
    write_git_commit, write_git_tree_from, GitError, GitImport, GitMap, GitObjectSource, GitOid,
    MapKind, ParentTree, Signature, WriteStats,
};
use omoplata_identity::{CommitId, Submission};
use omoplata_store::{ObjectId, Repository};
use omoplata_work::{
    flatten_tree, flatten_values, OpKind, OpLog, QueueRegistry, TreeFiles, WorkError,
};
use serde::{Deserialize, Serialize};

use crate::tree_merge::{merge_trees, restore_kinds};

/// The change id under which an imported git trunk tip is recorded as landed
/// (`public/trunk/git-import`; `public/git-import` before ADR-0022), so
/// `landed(trunk)` includes it.
pub(crate) const IMPORT_CHANGE: &str = "git-import";

/// Where omo `<queue>` and git last agreed, per queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BridgeState {
    /// The queue this state belongs to.
    pub queue: String,
    /// The op-log sequence number of the last trunk state that is in git.
    pub seq: Option<u64>,
    /// That trunk state's omo tree id.
    pub tree: Option<String>,
    /// The git commit holding that tree.
    pub commit: Option<String>,
    /// Git commits merged into trunk since the agreement point (ADR-0014),
    /// keyed by the op-log sequence number of the merge. The bridge writes
    /// each as the second parent of the commit for that trunk state.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub merges: BTreeMap<u64, MergedGit>,
}

/// A git commit merged into trunk and not yet bridged (ADR-0014).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MergedGit {
    /// The merged git commit.
    pub commit: String,
    /// The git ref it was imported from.
    pub git_ref: String,
    /// The omo tree it was imported as. `None` in a merge recorded before
    /// ADR-0031, whose trees did not say which files are executable or symlinks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// The merge base the tree merge used, so the bridge can merge the file
    /// modes such an old tree lost three-way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
}

/// The highest op-log horizon `omo op expire` may use without folding an
/// operation a git bridge has yet to export (ADR-0029): one past the oldest
/// bridge's agreement point, or its oldest pending merge. `u64::MAX` when no
/// bridge constrains it.
///
/// # Errors
/// If a bridge state file cannot be read or parsed.
pub(crate) fn expiry_floor(repo: &Repository) -> anyhow::Result<u64> {
    let mut floor = u64::MAX;
    for state in BridgeState::all(repo)? {
        if let Some(seq) = state.seq {
            floor = floor.min(seq.saturating_add(1));
        }
        if let Some(first) = state.merges.keys().next() {
            floor = floor.min(*first);
        }
    }
    Ok(floor)
}

/// Bridge state that parses but names a `what` that cannot be one.
fn malformed(what: &str) -> WorkError {
    WorkError::Decode(format!("bridge state names a malformed {what}"))
}

/// Load the id map. One that does not parse is damaged state of omo's own, not
/// git work that omo cannot read.
pub(crate) fn load_map(path: &Path) -> anyhow::Result<GitMap> {
    GitMap::load(path).map_err(|e| match e {
        GitError::Decode(_) | GitError::MalformedOid(_) => {
            WorkError::Decode(format!("{}: {e}", path.display())).into()
        }
        e => e.into(),
    })
}

impl BridgeState {
    /// Every queue's saved state, in the order of their file names.
    ///
    /// # Errors
    /// If a state file cannot be read or parsed.
    pub(crate) fn all(repo: &Repository) -> anyhow::Result<Vec<Self>> {
        let dir = repo.control_dir().join("git").join("bridge");
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let path = entry
                .with_context(|| format!("reading {}", dir.display()))?
                .path();
            if path.extension().is_some_and(|e| e == "json") {
                paths.push(path);
            }
        }
        paths.sort();
        paths
            .iter()
            .map(|path| {
                let bytes =
                    std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
                Self::decode(path, &bytes)
            })
            .collect()
    }

    fn decode(path: &Path, bytes: &[u8]) -> anyhow::Result<Self> {
        serde_json::from_slice(bytes)
            .map_err(|e| WorkError::Decode(format!("bridge state {}: {e}", path.display())).into())
    }

    /// The git commit and the omo tree that were last found to be the same.
    pub(crate) fn agreement(&self) -> anyhow::Result<Option<(GitOid, ObjectId)>> {
        let tree = self
            .tree
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|_| malformed("omo tree"))?;
        Ok(self.commit_oid()?.zip(tree))
    }

    fn path(repo: &Repository, queue: &str) -> PathBuf {
        repo.control_dir()
            .join("git")
            .join("bridge")
            .join(format!("{}.json", queue.replace(['/', '\\'], "_")))
    }

    pub(crate) fn load(repo: &Repository, queue: &str) -> anyhow::Result<Self> {
        let path = Self::path(repo, queue);
        match std::fs::read(&path) {
            Ok(bytes) => Self::decode(&path, &bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                queue: queue.to_owned(),
                ..Self::default()
            }),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn save(&self, repo: &Repository) -> anyhow::Result<()> {
        let path = Self::path(repo, &self.queue);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        omoplata_store::atomic_write(&path, serde_json::to_string_pretty(self)?.as_bytes())?;
        Ok(())
    }

    pub(crate) fn commit_oid(&self) -> anyhow::Result<Option<GitOid>> {
        self.commit
            .as_deref()
            .map(GitOid::from_hex)
            .transpose()
            .map_err(|_| malformed("git commit").into())
    }

    /// What omo trunk already holds of git: the agreement point plus every git
    /// commit merged since.
    fn git_heads(&self) -> anyhow::Result<Vec<GitOid>> {
        let mut heads: Vec<GitOid> = self.commit_oid()?.into_iter().collect();
        for merged in self.merges.values() {
            heads.push(
                GitOid::from_hex(&merged.commit).map_err(|_| malformed("merged git commit"))?,
            );
        }
        Ok(heads)
    }
}

/// The omo ref an imported git ref is recorded under: `HEAD` → `git/HEAD`,
/// `refs/heads/main` → `git/heads/main`, `refs/tags/v1` → `git/tags/v1`.
pub(crate) fn omo_ref_for_git(name: &str) -> String {
    format!("git/{}", name.strip_prefix("refs/").unwrap_or(name))
}

/// What [`record_import`] did to `trunk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrunkOutcome {
    /// Trunk was empty and now starts at the imported tip.
    Seeded { git_ref: String, commit: GitOid },
    /// Trunk still matched the last bridged point and moved forward to the
    /// imported tip, which descends from it.
    Advanced { git_ref: String, commit: GitOid },
    /// Trunk already was the imported tip, but recorded before ADR-0031: it now
    /// records which files are executable or symlinks.
    KindsRestored { git_ref: String, commit: GitOid },
    /// Trunk already is the imported tip.
    Unchanged,
    /// Trunk had diverged from git and was merged with the imported tip
    /// (`--merge`, ADR-0014).
    Merged {
        git_ref: String,
        commit: GitOid,
        /// The best common ancestor the three-way merge used.
        base: GitOid,
        /// Paths that took git's content.
        from_git: usize,
        /// Paths both sides changed, merged through the kernel gate.
        merged: usize,
    },
    /// Trunk had diverged and the merge conflicts; trunk was left alone.
    Conflicted {
        git_ref: String,
        commit: GitOid,
        base: GitOid,
        /// `(path, kind)` for every conflicting path.
        conflicts: Vec<(String, &'static str)>,
    },
    /// Trunk was left alone, for the stated reason.
    Kept(String),
}

/// What an import should do to trunk.
enum Decision {
    /// Trunk already is the imported tip.
    Unchanged,
    /// Seed or fast-forward trunk to the tip.
    Move(TrunkOutcome),
    /// Leave trunk alone, for the stated reason.
    Keep(String),
    /// Trunk and git diverged from `base`; a merge would reconcile them.
    Diverged { base: GitOid },
}

/// What [`record_import`] recorded.
#[derive(Debug, Clone)]
pub(crate) struct ImportRecord {
    /// `(omo ref, git ref, git oid, omo id)` for each imported ref.
    pub refs: Vec<(String, String, GitOid, ObjectId)>,
    /// How many op-log entries were appended.
    pub ops: usize,
    /// What happened to trunk.
    pub trunk: TrunkOutcome,
    /// Entries in the persisted id map after the merge.
    pub map_entries: usize,
}

/// Seed the working model from an import (issue #32). See the module docs.
///
/// `trunk_ref` names the git ref whose tip becomes omo `trunk`: `HEAD`
/// (default), a full ref name, a branch name, or a remote's branch
/// (`origin/main`).
pub(crate) fn record_import(
    repo: &Repository,
    import: &GitImport,
    trunk_ref: &str,
    merge: bool,
) -> anyhow::Result<ImportRecord> {
    let map_path = GitMap::path_in(repo);
    let mut map = load_map(&map_path)?;
    map.record_import(import)?;
    map.save(&map_path)?;

    let refs: Vec<(String, String, GitOid, ObjectId)> = import
        .refs
        .iter()
        .filter_map(|(name, oid)| {
            let omo = import.omo_id_of_commit(*oid)?.clone();
            let commit = import.peel_to_commit(*oid)?;
            Some((omo_ref_for_git(name), name.clone(), commit, omo))
        })
        .collect();
    let trunk_pick = pick_trunk(import, trunk_ref);

    let _guard = repo.lock()?;
    let log_path = OpLog::path_in(repo);
    let mut log = OpLog::load(&log_path)?;
    let before = log.next_seq();
    for (omo_ref, git_ref, commit, omo) in &refs {
        let target = CommitId::new(omo.to_string());
        if log.refs_now().get(omo_ref) != Some(&target) {
            log.set_ref(
                omo_ref.clone(),
                Some(target),
                Some(format!("git import {} ({git_ref})", commit.hex())),
            );
        }
    }

    let registry = QueueRegistry::load(QueueRegistry::path_in(repo))?;
    let mut state = BridgeState::load(repo, "trunk")?;
    let trunk = match trunk_pick {
        None => TrunkOutcome::Kept(format!("no git ref named {trunk_ref} points at a commit")),
        Some((git_ref, commit)) => {
            let imported = import
                .omo_id_of_commit(commit)
                .context("imported trunk commit has no tree")?;
            let ours = log
                .refs_now()
                .get("reconciled/trunk")
                .and_then(|c| c.as_str().parse::<ObjectId>().ok());
            // Only a commit trunk can move to is read as its successor: for
            // any other, half-resolved text there is not trunk's concern yet.
            let tree = match ours {
                Some(ours) if follows_agreement(&state, &ours, import, commit)? => {
                    crate::tree_merge::succeed_with(repo, &ours, imported)?
                }
                _ => imported.clone(),
            }
            .to_string();
            let decision = decide_trunk(
                &log.refs_now(),
                &registry,
                &state,
                import,
                &git_ref,
                commit,
                &tree,
            )?;
            match decision {
                Decision::Unchanged => TrunkOutcome::Unchanged,
                Decision::Keep(reason) => TrunkOutcome::Kept(reason),
                Decision::Diverged { .. } if !merge => TrunkOutcome::Kept(format!(
                    "trunk and git {} have both moved since they last agreed; rerun with \
                     `--merge` to merge them, or merge the bridged branch in git",
                    short_hex(commit)
                )),
                Decision::Diverged { base } => {
                    merge_into_trunk(repo, &mut log, &mut state, import, &git_ref, commit, base)?
                }
                Decision::Move(moved) => {
                    let note = format!("git import {} ({git_ref})", commit.hex());
                    let target = CommitId::new(tree.clone());
                    log.set_ref(
                        omoplata_work::queue_ref(
                            "trunk",
                            &omoplata_identity::ChangeId::new(IMPORT_CHANGE),
                        ),
                        Some(target.clone()),
                        Some(note.clone()),
                    );
                    let seq = log
                        .set_ref("reconciled/trunk", Some(target), Some(note))
                        .seq;
                    state = BridgeState {
                        queue: "trunk".to_owned(),
                        seq: Some(seq),
                        tree: Some(tree),
                        commit: Some(commit.hex()),
                        merges: BTreeMap::new(),
                    };
                    moved
                }
            }
        }
    };
    let ops = usize::try_from(log.next_seq() - before).unwrap_or(usize::MAX);
    log.save(&log_path)?;
    if matches!(
        trunk,
        TrunkOutcome::Seeded { .. }
            | TrunkOutcome::Advanced { .. }
            | TrunkOutcome::KindsRestored { .. }
            | TrunkOutcome::Merged { .. }
    ) {
        state.save(repo)?;
    }
    Ok(ImportRecord {
        refs,
        ops,
        trunk,
        map_entries: map.len(),
    })
}

fn short_hex(oid: GitOid) -> String {
    oid.hex().chars().take(7).collect()
}

/// Whether trunk is still what git last agreed with, and `commit` is that
/// commit or a later one.
fn follows_agreement(
    state: &BridgeState,
    trunk: &ObjectId,
    import: &GitImport,
    commit: GitOid,
) -> anyhow::Result<bool> {
    Ok(state.tree.as_deref() == Some(trunk.to_string().as_str())
        && state
            .commit_oid()?
            .is_some_and(|last| last == commit || import.is_ancestor(last, commit)))
}

/// Decide what an import does to trunk.
fn decide_trunk(
    refs: &BTreeMap<String, CommitId>,
    registry: &QueueRegistry,
    state: &BridgeState,
    import: &GitImport,
    git_ref: &str,
    commit: GitOid,
    tree: &str,
) -> anyhow::Result<Decision> {
    let current = refs.get("reconciled/trunk").map(ToString::to_string);
    if current.is_none() && !trunk_has_landings(refs, registry) {
        return Ok(Decision::Move(TrunkOutcome::Seeded {
            git_ref: git_ref.to_owned(),
            commit,
        }));
    }
    if current.as_deref() == Some(tree) && state.commit.as_deref() == Some(commit.hex().as_str()) {
        return Ok(Decision::Unchanged);
    }
    let at_agreement = current.is_some() && current == state.tree && state.merges.is_empty();
    if at_agreement && state.commit.as_deref() == Some(commit.hex().as_str()) {
        // The same commit imports as a different tree only because an older omo
        // recorded it without file kinds (ADR-0031).
        return Ok(Decision::Move(TrunkOutcome::KindsRestored {
            git_ref: git_ref.to_owned(),
            commit,
        }));
    }
    let heads = state.git_heads()?;
    if !heads.is_empty() && import.ancestors_of(&heads).contains(&commit) {
        // Git has nothing trunk lacks.
        return Ok(Decision::Keep(if state.merges.is_empty() {
            format!(
                "trunk is ahead of git {}; run `omo git bridge` and push the bridged branch",
                short_hex(commit)
            )
        } else {
            format!(
                "git {} is already merged into trunk; run `omo git bridge` to write the \
                 merge commit",
                short_hex(commit)
            )
        }));
    }
    let last = state.commit_oid()?;
    let fast_forward = at_agreement && last.is_some_and(|last| import.is_ancestor(last, commit));
    if fast_forward {
        return Ok(Decision::Move(TrunkOutcome::Advanced {
            git_ref: git_ref.to_owned(),
            commit,
        }));
    }
    if current.is_none() || last.is_none() {
        return Ok(Decision::Keep(
            "trunk has omo landings but no point where it agreed with git; run \
             `omo git bridge` and merge the bridged branch in git"
                .to_owned(),
        ));
    }
    let bases = import.merge_bases(&heads, commit);
    Ok(match bases.as_slice() {
        [base] => Decision::Diverged { base: *base },
        [] => Decision::Keep(format!(
            "trunk's git history and {} share no commit in this import (is the last bridged \
             commit in this repository?)",
            short_hex(commit)
        )),
        many => Decision::Keep(format!(
            "trunk and git {} have {} best common ancestors (a criss-cross history); merge \
             them in git",
            short_hex(commit),
            many.len()
        )),
    })
}

/// The branch a merged ref names, for commit messages: `HEAD` is resolved to
/// the branch that points at the same commit (`main`, then `master`, then the
/// first by name), since "Merge git HEAD" says nothing once it is in history.
fn branch_name(import: &GitImport, git_ref: &str, commit: GitOid) -> String {
    if git_ref != "HEAD" {
        return git_ref.to_owned();
    }
    let at_commit: Vec<&str> = import
        .refs
        .iter()
        .filter(|(name, oid)| {
            name.starts_with("refs/heads/") && import.peel_to_commit(*oid) == Some(commit)
        })
        .map(|(name, _)| name.as_str())
        .collect();
    ["refs/heads/main", "refs/heads/master"]
        .into_iter()
        .find(|n| at_commit.contains(n))
        .or_else(|| at_commit.first().copied())
        .unwrap_or(git_ref)
        .to_owned()
}

/// Merge the imported tip `commit` into trunk over `base` (ADR-0014). On a
/// clean merge, trunk moves to the merged tree and the merge is recorded in
/// `state` for the bridge; on a conflict, nothing is written.
fn merge_into_trunk(
    repo: &Repository,
    log: &mut OpLog,
    state: &mut BridgeState,
    import: &GitImport,
    git_ref: &str,
    commit: GitOid,
    base: GitOid,
) -> anyhow::Result<TrunkOutcome> {
    let tree_of = |c: GitOid| {
        import
            .omo_id_of_commit(c)
            .cloned()
            .with_context(|| format!("git commit {} has no imported tree", c.hex()))
    };
    let base_tree = tree_of(base)?;
    let theirs = tree_of(commit)?;
    let ours: ObjectId = log
        .refs_now()
        .get("reconciled/trunk")
        .context("trunk has no reconciled head to merge into")?
        .as_str()
        .parse()
        .map_err(|_| anyhow::anyhow!("reconciled/trunk is not an object id"))?;
    let ours = with_restored_kinds(repo, state, import, &ours)?;
    let merge = merge_trees(repo, &base_tree, &ours, &theirs)?;
    let Some(merged) = merge.tree else {
        return Ok(TrunkOutcome::Conflicted {
            git_ref: git_ref.to_owned(),
            commit,
            base,
            conflicts: merge
                .conflicts
                .iter()
                .map(|(path, kind)| (path.clone(), kind.as_str()))
                .collect(),
        });
    };
    let note = format!("git merge {} ({git_ref}) into trunk", commit.hex());
    log.set_ref(
        omoplata_work::queue_ref("trunk", &omoplata_identity::ChangeId::new(IMPORT_CHANGE)),
        Some(CommitId::new(theirs.to_string())),
        Some(note.clone()),
    );
    let seq = log
        .set_ref(
            "reconciled/trunk",
            Some(CommitId::new(merged.to_string())),
            Some(note),
        )
        .seq;
    "trunk".clone_into(&mut state.queue);
    state.merges.insert(
        seq,
        MergedGit {
            commit: commit.hex(),
            git_ref: branch_name(import, git_ref, commit),
            tree: Some(theirs.to_string()),
            base: Some(base.hex()),
        },
    );
    Ok(TrunkOutcome::Merged {
        git_ref: git_ref.to_owned(),
        commit,
        base,
        from_git: merge.from_theirs.len(),
        merged: merge.merged.len(),
    })
}

/// Trunk's files, with the kinds that git commits imported before ADR-0031 lost
/// put back from this import. Without this, the merge would read every such
/// file as a deliberate `chmod -x` (or a symlink turned into a file) in omo.
fn with_restored_kinds(
    repo: &Repository,
    state: &BridgeState,
    import: &GitImport,
    trunk: &ObjectId,
) -> anyhow::Result<TreeFiles> {
    let mut files = flatten_values(repo, trunk)?;
    let merged = state
        .merges
        .values()
        .map(|m| (Some(&m.commit), m.tree.as_ref()));
    for (commit, tree) in
        std::iter::once((state.commit.as_ref(), state.tree.as_ref())).chain(merged)
    {
        let Some(commit) = commit else { continue };
        let commit = GitOid::from_hex(commit).map_err(|_| malformed("git commit"))?;
        let Some(faithful) = import.omo_id_of_commit(commit) else {
            continue;
        };
        let recorded = tree
            .map(|t| t.parse::<ObjectId>())
            .transpose()
            .map_err(|_| malformed("omo tree"))?;
        if recorded.as_ref() == Some(faithful) {
            continue;
        }
        let recorded = recorded.map(|t| flatten_tree(repo, &t)).transpose()?;
        let faithful = flatten_tree(repo, faithful)?;
        restore_kinds(&mut files, recorded.as_ref(), &faithful);
    }
    Ok(files)
}

/// Choose the imported git ref that becomes trunk.
fn pick_trunk(import: &GitImport, wanted: &str) -> Option<(String, GitOid)> {
    let find = |name: &str| {
        import
            .refs
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(n, oid)| Some((n.clone(), import.peel_to_commit(*oid)?)))
    };
    let mut candidates = ["", "refs/heads/", "refs/remotes/"]
        .map(|prefix| format!("{prefix}{wanted}"))
        .to_vec();
    if wanted == "HEAD" {
        candidates.extend(["refs/heads/main".to_owned(), "refs/heads/master".to_owned()]);
    }
    candidates.iter().find_map(|c| find(c))
}

/// Whether trunk already has landed state other than an import seed.
fn trunk_has_landings(refs: &BTreeMap<String, CommitId>, registry: &QueueRegistry) -> bool {
    omoplata_work::landed_on(refs, omoplata_work::TRUNK, |q| registry.get(q).is_some())
        .keys()
        .any(|change| *change != IMPORT_CHANGE)
}

/// What one [`bridge`] run did.
#[derive(Debug, Clone)]
pub(crate) struct BridgeReport {
    /// The git branch that was updated.
    pub branch: String,
    /// `(git commit, omo tree, subject)` for every commit written, oldest first.
    pub commits: Vec<(GitOid, String, String)>,
    /// Where the branch points now (None when nothing has been bridged and
    /// trunk never came from git).
    pub tip: Option<GitOid>,
    /// Whether the branch moved in this run.
    pub moved: bool,
    /// Git objects written and reused.
    pub stats: WriteStats,
}

/// Write omo-native landings on `queue` into the git repository at `git_path`
/// as commits on `branch` (issue #34). See the module docs.
pub(crate) fn bridge(
    repo: &Repository,
    git_path: &Path,
    queue: &str,
    branch: &str,
    author: &Signature,
) -> anyhow::Result<BridgeReport> {
    let git_dir = resolve_git_dir(git_path)?;
    let branch = if branch.starts_with("refs/") {
        branch.to_owned()
    } else {
        format!("refs/heads/{branch}")
    };
    check_branch_writable(&git_dir, &branch)?;
    // Hold the repository lock for the whole run, so no landing interleaves
    // with the walk over the op log.
    let _guard = repo.lock()?;
    let log = OpLog::load(OpLog::path_in(repo))?;
    let map_path = GitMap::path_in(repo);
    let mut run = Run {
        repo,
        queue,
        head_ref: format!("reconciled/{queue}"),
        queues: registry_names(repo),
        titles: submission_titles(repo),
        author,
        state: BridgeState::load(repo, queue)?,
        map: load_map(&map_path)?,
        src: GitObjectSource::new(&git_dir),
        stats: WriteStats::default(),
        commits: Vec::new(),
        landed: Vec::new(),
        landed_subs: Vec::new(),
    };
    let start = run.state.seq.map_or(0, |s| s + 1);
    // A first bridge run over an expired log (ADR-0029) starts from the trunk
    // the checkpoint holds; `omo op expire` never folds past an existing
    // bridge's agreement point, so a later run never needs it.
    if let Some(cp) = log.checkpoint().filter(|c| start < c.next) {
        if let Some(tree) = cp.refs.get(&run.head_ref) {
            run.emit(cp.next - 1, tree.to_string())?;
        }
    }
    for op in log.operations().iter().filter(|op| op.seq >= start) {
        run.observe(&log, op)?;
    }

    run.map.save(&map_path)?;
    queue.clone_into(&mut run.state.queue);
    // Record the new agreement point before moving the branch: if the process
    // dies in between, the branch lags at an ancestor and the next run moves it.
    run.state.save(repo)?;
    let tip = run.state.commit_oid()?;
    let moved = match tip {
        Some(tip) => sync_branch(&git_dir, &branch, tip, &mut run.src)?,
        None => false,
    };
    Ok(BridgeReport {
        branch,
        commits: run.commits,
        tip,
        moved,
        stats: run.stats,
    })
}

/// One bridge run's working state.
struct Run<'a> {
    repo: &'a Repository,
    queue: &'a str,
    /// `reconciled/<queue>`.
    head_ref: String,
    /// Registered queue names, to attribute `public/…` refs.
    queues: Vec<String>,
    /// Submission titles by submission id and by change id.
    titles: (BTreeMap<String, String>, BTreeMap<String, String>),
    author: &'a Signature,
    /// The agreement point, advanced as commits are written.
    state: BridgeState,
    map: GitMap,
    src: GitObjectSource,
    stats: WriteStats,
    commits: Vec<(GitOid, String, String)>,
    /// Changes and submissions landed since the last written commit.
    landed: Vec<String>,
    landed_subs: Vec<String>,
}

impl Run<'_> {
    /// Fold one op-log entry into the run: note landings, and write a commit
    /// when the queue's merged head moved to new content.
    fn observe(&mut self, log: &OpLog, op: &omoplata_work::Operation) -> anyhow::Result<()> {
        if let Some(change) = landed_change(&op.kind, op.note.as_deref(), self.queue, &self.queues)
        {
            self.landed.push(change);
            if let Some(sub) = op.note.as_deref().and_then(submission_of_note) {
                if !self.landed_subs.contains(&sub) {
                    self.landed_subs.push(sub);
                }
            }
        }
        let moves_head = match &op.kind {
            OpKind::SetRef { name, .. } => name == &self.head_ref,
            OpKind::Undo { .. } => true,
            _ => false,
        };
        if !moves_head {
            return Ok(());
        }
        let Some(tree) = log
            .refs_at(op.seq)
            .and_then(|refs| refs.get(&self.head_ref).map(ToString::to_string))
        else {
            return Ok(());
        };
        let is_merge = self.state.merges.contains_key(&op.seq);
        if !is_merge && Some(&tree) == self.state.tree.as_ref() {
            return Ok(());
        }
        self.emit(op.seq, tree)
    }

    /// Write the git tree (and, if it differs from the parent's, a commit) for
    /// the merged-head state `tree` reached at op `seq`.
    fn emit(&mut self, seq: u64, tree: String) -> anyhow::Result<()> {
        let omo_tree: ObjectId = tree
            .parse()
            .map_err(|_| anyhow::anyhow!("{} at op #{seq} is not an object id", self.head_ref))?;
        let parent = self.state.commit_oid()?;
        // A trunk state that merged git work (ADR-0014) gets the merged git
        // commit as its second parent.
        let merge = self.state.merges.get(&seq).cloned();
        let merge_parent = match &merge {
            Some(m) => {
                let oid =
                    GitOid::from_hex(&m.commit).map_err(|_| malformed("merged git commit"))?;
                anyhow::ensure!(
                    self.src.contains(oid)?,
                    "git commit {} merged into {} at op #{seq} is not in this git repository; \
                     bridge into the repository it was imported from",
                    m.commit,
                    self.queue
                );
                Some(oid)
            }
            None => None,
        };
        let base = match parent {
            Some(c) => commit_tree(&mut self.src, c)?,
            None => None,
        };
        let recorded = |tree: Option<&String>| -> anyhow::Result<Option<ObjectId>> {
            tree.map(|t| t.parse())
                .transpose()
                .map_err(|_| malformed("omo tree").into())
        };
        let mut parent_trees = Vec::new();
        if let Some(git) = base {
            let omo = recorded(self.state.tree.as_ref())?;
            parent_trees.push(ParentTree { git, omo });
        }
        if let Some(git) = match merge_parent {
            Some(mp) => commit_tree(&mut self.src, mp)?,
            None => None,
        } {
            let omo = recorded(merge.as_ref().and_then(|m| m.tree.as_ref()))?;
            parent_trees.push(ParentTree { git, omo });
        }
        let mode_base = match merge.as_ref().and_then(|m| m.base.as_deref()) {
            Some(hex) => {
                let oid = GitOid::from_hex(hex).map_err(|_| malformed("merge base"))?;
                commit_tree(&mut self.src, oid)?
            }
            None => None,
        };
        let git_tree = write_git_tree_from(
            self.repo,
            &omo_tree,
            &parent_trees,
            mode_base,
            &mut self.src,
            &mut self.map,
            &mut self.stats,
        )?;
        self.state.seq = Some(seq);
        self.state.tree = Some(tree.clone());
        self.state.merges.retain(|&s, _| s > seq);
        if base != Some(git_tree) || merge_parent.is_some() {
            let names = Titles {
                by_submission: &self.titles.0,
                by_change: &self.titles.1,
                submissions: &self.landed_subs,
            };
            let (subject, message) = match &merge {
                Some(m) => merge_message(self.queue, m, &tree, seq),
                None => commit_message(self.queue, &self.landed, &names, &tree, seq),
            };
            let parents: Vec<GitOid> = parent.into_iter().chain(merge_parent).collect();
            let commit = write_git_commit(
                &mut self.src,
                git_tree,
                &parents,
                self.author,
                self.author,
                &message,
            )?;
            // A trunk state with conflicts reads back from git as text, a
            // different tree, so the pair is not one the map may hold.
            if self.map.get(&git_tree).is_some_and(|e| e.omo == omo_tree) {
                self.map.insert(commit, MapKind::Commit, omo_tree)?;
            }
            self.commits.push((commit, tree, subject));
            self.state.commit = Some(commit.hex());
        }
        // A state identical to the parent's (e.g. undo then redo) writes no
        // commit; either way the landings so far are accounted for.
        self.landed.clear();
        self.landed_subs.clear();
        Ok(())
    }
}

/// Move `branch` to `tip` if it is absent or at an ancestor of `tip`.
/// Returns whether it moved.
fn sync_branch(
    git_dir: &Path,
    branch: &str,
    tip: GitOid,
    src: &mut GitObjectSource,
) -> anyhow::Result<bool> {
    let current = omoplata_git::read_refs(git_dir)?
        .into_iter()
        .find(|(name, _)| name == branch)
        .map(|(_, oid)| oid);
    match current {
        Some(c) if c == tip => Ok(false),
        Some(c) if !is_ancestor(src, c, tip)? => Err(omoplata_git::GitError::RefMoved {
            name: branch.to_owned(),
            expected: format!("an ancestor of {}", tip.hex()),
            found: c.hex(),
        }
        .into()),
        _ => {
            update_branch(git_dir, branch, current, tip)?;
            Ok(true)
        }
    }
}

/// The change a `SetRef public/…` op lands on `queue`, if it is one. A ref
/// move recorded by the ADR-0022 migration is not a landing.
fn landed_change(
    kind: &OpKind,
    note: Option<&str>,
    queue: &str,
    queues: &[String],
) -> Option<String> {
    let OpKind::SetRef {
        name, new: Some(_), ..
    } = kind
    else {
        return None;
    };
    if note.is_some_and(|n| n.starts_with(omoplata_work::MIGRATION_NOTE)) {
        return None;
    }
    let landed = omoplata_work::parse_landed_ref(name, |q| queues.iter().any(|r| r == q))?;
    (landed.queue == queue && landed.change != IMPORT_CHANGE).then(|| landed.change.to_owned())
}

fn registry_names(repo: &Repository) -> Vec<String> {
    QueueRegistry::load(QueueRegistry::path_in(repo))
        .map(|r| r.queues().iter().map(|q| q.name.clone()).collect())
        .unwrap_or_default()
}

/// The submission id in a landing note (`land change X via submission S`).
pub(crate) fn submission_of_note(note: &str) -> Option<String> {
    let rest = note.split_once(" via submission ")?.1;
    rest.split_whitespace().next().map(ToOwned::to_owned)
}

/// Submission titles from `.omoplata/submissions/*.json`: by submission id,
/// and by change id (for landings recorded before notes named the submission).
pub(crate) fn submission_titles(
    repo: &Repository,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut by_sub = BTreeMap::new();
    let mut by_change = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(repo.control_dir().join("submissions")) else {
        return (by_sub, by_change);
    };
    for entry in entries.flatten() {
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        if let Ok(sub) = serde_json::from_slice::<Submission>(&bytes) {
            for change in &sub.changes {
                by_change.insert(change.to_string(), sub.title.clone());
            }
            by_sub.insert(sub.id.to_string(), sub.title.clone());
        }
    }
    (by_sub, by_change)
}

/// Where a bridged commit's subject comes from.
struct Titles<'a> {
    by_submission: &'a BTreeMap<String, String>,
    by_change: &'a BTreeMap<String, String>,
    /// The submissions landed in this step, in landing order.
    submissions: &'a [String],
}

/// `(subject, full message)` for a bridged trunk state.
fn commit_message(
    queue: &str,
    landed: &[String],
    titles: &Titles<'_>,
    tree: &str,
    seq: u64,
) -> (String, String) {
    let mut subjects: Vec<&str> = Vec::new();
    let from_subs = titles
        .submissions
        .iter()
        .filter_map(|s| titles.by_submission.get(s));
    let from_changes = landed.iter().filter_map(|c| titles.by_change.get(c));
    let found: Vec<&String> = if titles.submissions.is_empty() {
        from_changes.collect()
    } else {
        from_subs.collect()
    };
    for title in found {
        if !subjects.contains(&title.as_str()) {
            subjects.push(title);
        }
    }
    let subject = if !subjects.is_empty() {
        subjects.join("; ")
    } else if !landed.is_empty() {
        format!("Land {} on {queue}", landed.join(", "))
    } else {
        format!("Update {queue} (omo op #{seq})")
    };
    let mut message = format!("{subject}\n\n");
    if !landed.is_empty() {
        message.push_str("Landed in omo queue ");
        message.push_str(queue);
        message.push_str(": ");
        message.push_str(&landed.join(", "));
        message.push_str("\n\n");
    }
    message.push_str("Omo-Tree: ");
    message.push_str(tree);
    message.push_str("\nOmo-Op: ");
    message.push_str(&seq.to_string());
    message.push('\n');
    (subject, message)
}

/// `(subject, full message)` for a trunk state that merged a git commit.
fn merge_message(queue: &str, merged: &MergedGit, tree: &str, seq: u64) -> (String, String) {
    let short: String = merged.commit.chars().take(7).collect();
    let name = merged
        .git_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&merged.git_ref);
    let subject = format!("Merge git {name} ({short}) into omo {queue}");
    let message = format!(
        "{subject}\n\nMerged git commit {} from {} into omo queue {queue} through the \
         kernel-gated tree merge.\n\nOmo-Tree: {tree}\nOmo-Op: {seq}\n",
        merged.commit, merged.git_ref
    );
    (subject, message)
}

/// The signature for bridged commits: `--author "Name <email>"`, else
/// `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL`, else `omo <omo@localhost>`. The time is
/// `SOURCE_DATE_EPOCH` when set (reproducible output), else now, in UTC.
pub(crate) fn signature(author: Option<&str>) -> anyhow::Result<Signature> {
    let ident = match author {
        Some(a) => {
            let a = a.trim();
            anyhow::ensure!(
                a.contains('<') && a.ends_with('>'),
                "--author must look like \"Name <email>\", got {a:?}"
            );
            a.to_owned()
        }
        None => match (
            std::env::var("GIT_AUTHOR_NAME"),
            std::env::var("GIT_AUTHOR_EMAIL"),
        ) {
            (Ok(name), Ok(email)) => format!("{name} <{email}>"),
            _ => "omo <omo@localhost>".to_owned(),
        },
    };
    let when = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(v) => v
            .parse::<i64>()
            .context("SOURCE_DATE_EPOCH is not an integer")?,
        Err(_) => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)),
    };
    Ok(Signature {
        ident,
        when,
        tz: "+0000".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_refs_map_under_git_prefix() {
        assert_eq!(omo_ref_for_git("HEAD"), "git/HEAD");
        assert_eq!(omo_ref_for_git("refs/heads/main"), "git/heads/main");
        assert_eq!(omo_ref_for_git("refs/tags/v1.0"), "git/tags/v1.0");
    }

    #[test]
    fn landed_change_reads_trunk_and_named_queues() {
        let set = |name: &str| OpKind::SetRef {
            name: name.to_owned(),
            old: None,
            new: Some(CommitId::new("sha256:00")),
        };
        let queues = vec!["release".to_owned()];
        assert_eq!(
            landed_change(&set("public/ws/a"), None, "trunk", &queues).as_deref(),
            Some("ws/a")
        );
        assert_eq!(
            landed_change(&set("public/release/x"), None, "trunk", &queues),
            None
        );
        assert_eq!(
            landed_change(&set("public/release/x"), None, "release", &queues).as_deref(),
            Some("x")
        );
        assert_eq!(
            landed_change(&set("public/git-import"), None, "trunk", &queues),
            None
        );
        assert_eq!(landed_change(&set("ws/a"), None, "trunk", &queues), None);
        // ADR-0022: current-layout refs, including issue #50's trunk change
        // named after a queue, and migration moves that are not landings.
        assert_eq!(
            landed_change(&set("public/trunk/release/x"), None, "trunk", &queues).as_deref(),
            Some("release/x")
        );
        assert_eq!(
            landed_change(&set("public/trunk/release/x"), None, "release", &queues),
            None
        );
        assert_eq!(
            landed_change(&set("public/trunk/git-import"), None, "trunk", &queues),
            None
        );
        let moved = format!(
            "{} public/release/x -> public/trunk/release/x",
            omoplata_work::MIGRATION_NOTE
        );
        assert_eq!(
            landed_change(
                &set("public/trunk/release/x"),
                Some(&moved),
                "trunk",
                &queues
            ),
            None
        );
    }

    #[test]
    fn commit_message_prefers_submission_titles() {
        let mut by_change = BTreeMap::new();
        by_change.insert("ws/a".to_owned(), "Older title".to_owned());
        let mut by_submission = BTreeMap::new();
        by_submission.insert("s2".to_owned(), "Add pilot".to_owned());
        let subs = vec!["s2".to_owned()];
        let titles = Titles {
            by_submission: &by_submission,
            by_change: &by_change,
            submissions: &subs,
        };
        let (subject, message) =
            commit_message("trunk", &["ws/a".to_owned()], &titles, "sha256:ab", 7);
        assert_eq!(subject, "Add pilot", "the landed submission wins");
        assert!(message.contains("Omo-Tree: sha256:ab\nOmo-Op: 7\n"));
        let legacy = Titles {
            submissions: &[],
            ..titles
        };
        let (subject, _) = commit_message("trunk", &["ws/a".to_owned()], &legacy, "t", 1);
        assert_eq!(
            subject, "Older title",
            "notes without a submission fall back"
        );
        let (subject, _) = commit_message("trunk", &["ws/b".to_owned()], &legacy, "t", 1);
        assert_eq!(subject, "Land ws/b on trunk");
        let (subject, _) = commit_message("trunk", &[], &legacy, "t", 3);
        assert_eq!(subject, "Update trunk (omo op #3)");
    }

    #[test]
    fn merge_message_names_the_branch_and_keeps_trailers() {
        let merged = MergedGit {
            commit: "03b55c6aa1".to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            tree: None,
            base: None,
        };
        let (subject, message) = merge_message("trunk", &merged, "sha256:ab", 9);
        assert_eq!(subject, "Merge git main (03b55c6) into omo trunk");
        assert!(message.contains("Merged git commit 03b55c6aa1 from refs/heads/main"));
        assert!(message.ends_with("Omo-Tree: sha256:ab\nOmo-Op: 9\n"));
    }

    #[test]
    fn bridge_state_without_merges_still_loads_and_omits_them() {
        let old = r#"{"queue":"trunk","seq":3,"tree":"sha256:ab","commit":"cd"}"#;
        let state: BridgeState = serde_json::from_str(old).unwrap();
        assert!(state.merges.is_empty());
        assert!(!serde_json::to_string(&state).unwrap().contains("merges"));
    }

    #[test]
    fn submission_is_read_from_landing_notes() {
        assert_eq!(
            submission_of_note("land change ws/a via submission s1 (queue r)").as_deref(),
            Some("s1")
        );
        assert_eq!(submission_of_note("land change ws/a"), None);
    }

    #[test]
    fn author_flag_is_validated() {
        assert!(signature(Some("Ada <ada@example.com>")).is_ok());
        assert!(signature(Some("no email")).is_err());
    }
}
