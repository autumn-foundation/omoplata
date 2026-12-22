//! **Workspaces** — multiple working copies over one shared `.omoplata`
//! (design-doc milestone **M2**, §5.1, principle **P4**).
//!
//! # What the design doc asks for
//!
//! The design doc specifies the working-copy model but does not pin a
//! multi-working-directory *workspace* registry; the relevant text is:
//!
//! **§9 M2** — *"`omoplata-identity` + `omoplata-work`: init/commit/rebase/undo
//! on a real repo; conflicts ride through rebases."* — this module supplies the
//! **commit** half of that milestone (the everyday-loop `omo commit`).
//!
//! **§3 P4 — No index, no stash, universal undo:** *"Working copy is a commit,
//! auto-snapshotted. Every repository mutation is an entry in the operation
//! log."* — a workspace's working directory is snapshotted into a `tree` object
//! and that tree *is* the commit ([`snapshot`]); every commit/switch is one
//! op-log entry ([`OpKind::Commit`] / [`OpKind::Switch`]).
//!
//! **§5.1 — Objects and snapshots:** *"Content-addressed blobs and trees,
//! SHA-256 … Tree-at-time-T is O(path) as in git."* — [`snapshot`] and
//! [`materialize`] are the filesystem ⇄ tree bridge over that store.
//!
//! **§10 Prior Art (Jujutsu):** the doc adopts jj's *"WC-as-commit … op log"*.
//! Where the doc is silent on the multi-working-copy shape, this module follows
//! the **jj workspace model**: a workspace is its own working directory plus its
//! own current-change pointer, and every workspace shares one object store, one
//! op log, and one set of refs under a single `.omoplata`. Workspace operations
//! append **workspace-scoped** ops to that shared log.
//!
//! # Model
//!
//! A [`Workspace`] is `{ name, working_dir, change }`: a stable
//! [`ChangeId`](omoplata_identity::ChangeId) minted once at registration, whose
//! **tip** is tracked in the shared op log's ref map (keyed by the change id, as
//! [`OpKind::Commit`]/[`OpKind::Switch`]/[`OpKind::Rebase`] all fold). The
//! [`WorkspaceRegistry`] is the set of workspaces, persisted at
//! `.omoplata/workspaces.json` and mutated only under the repository lock via
//! [`WorkspaceRegistry::mutate_locked`] so concurrent `omo` processes always see
//! a consistent set.
//!
//! # Concurrency
//!
//! Every mutation of shared state holds [`Repository::lock`]: registry edits go
//! through [`WorkspaceRegistry::mutate_locked`], and commit/switch go through
//! [`OpLog::mutate_locked`]. Reads (listing workspaces, reading the op log,
//! reading objects) are lock-free because [`atomic_write`] guarantees no reader
//! ever observes a torn file. The object store itself is already concurrency
//! safe (content-addressed, atomic, idempotent writes), so [`snapshot`] and
//! [`materialize`] need no additional locking.
//!
//! No `unwrap`/`expect`/`panic` appears in non-test code; every fallible step
//! returns [`WorkError`].
//!
//! [`atomic_write`]: omoplata_store::atomic_write
//! [`Repository::lock`]: omoplata_store::Repository::lock

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use omoplata_algebra::FileTerm;
use omoplata_identity::{ChangeId, CommitId};
use omoplata_store::{
    atomic_write, Blob, EntryKind, Object, ObjectBatch, ObjectId, Repository, Tree,
};
use serde::{Deserialize, Serialize};

use crate::error::WorkError;
use crate::file_kind::{refuse_symlink_at, write_file, KindReader, PROBE_PREFIX};
use crate::oplog::{OpKind, OpLog};
use crate::provenance::LegacyValues;
use crate::tree_files::{flatten_tree, read_term, term_object, TreeFiles};

/// Control-directory names that a snapshot never descends into and a checkout
/// never removes: the omoplata store and any colocated git directory.
const CONTROL_NAMES: [&str; 2] = [omoplata_store::CONTROL_DIR, ".git"];

/// A single registered workspace: a working directory plus its current change.
///
/// The `change` is a stable [`ChangeId`] minted at registration; its **tip**
/// (the commit the working directory currently reflects) lives in the shared op
/// log's ref map keyed by `change`, so it advances atomically with every
/// [`OpKind::Commit`] and [`OpKind::Switch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    /// The workspace's unique, human-facing name (e.g. `"w1"`).
    pub name: String,
    /// The absolute path to this workspace's working directory.
    pub working_dir: PathBuf,
    /// The stable change whose tip this workspace tracks.
    pub change: ChangeId,
}

/// The set of registered workspaces, persisted in the shared `.omoplata`.
///
/// Order is preserved by registration order; names are unique. Persisted as
/// pretty JSON at [`WorkspaceRegistry::path_in`] and mutated only under the
/// repository lock ([`mutate_locked`](WorkspaceRegistry::mutate_locked)).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRegistry {
    workspaces: Vec<Workspace>,
}

impl WorkspaceRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The canonical registry path: `.omoplata/workspaces.json`.
    #[must_use]
    pub fn path_in(repo: &Repository) -> PathBuf {
        repo.control_dir().join("workspaces.json")
    }

    /// Every registered workspace, in registration order.
    #[must_use]
    pub fn workspaces(&self) -> &[Workspace] {
        &self.workspaces
    }

    /// Borrow a workspace by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.name == name)
    }

    /// Register a new workspace, minting a fresh current-change pointer.
    ///
    /// The change id is derived from the (unique) workspace name so that it is
    /// stable and legible; each workspace therefore advances an independent ref,
    /// which is what keeps concurrent commits in different workspaces from
    /// clobbering one another.
    ///
    /// # Errors
    ///
    /// [`WorkError::WorkspaceExists`] if a workspace with `name` is already
    /// registered.
    pub fn add(
        &mut self,
        name: impl Into<String>,
        working_dir: PathBuf,
    ) -> Result<&Workspace, WorkError> {
        let name = name.into();
        if self.get(&name).is_some() {
            return Err(WorkError::WorkspaceExists(name));
        }
        let change = ChangeId::new(format!("ws/{name}"));
        self.workspaces.push(Workspace {
            name,
            working_dir,
            change,
        });
        // `push` guarantees a last element; index is in range.
        let idx = self.workspaces.len() - 1;
        Ok(&self.workspaces[idx])
    }

    /// Repoint a workspace's current change (the `omo switch` mutation).
    ///
    /// The workspace keeps its name and working directory but now tracks
    /// `change`'s tip, so it edits that change going forward. The change's
    /// recorded history is untouched; only this workspace's pointer moves.
    ///
    /// # Errors
    ///
    /// [`WorkError::UnknownWorkspace`] if no workspace with `name` is registered.
    pub fn set_change(&mut self, name: &str, change: ChangeId) -> Result<(), WorkError> {
        let ws = self
            .workspaces
            .iter_mut()
            .find(|w| w.name == name)
            .ok_or_else(|| WorkError::UnknownWorkspace(name.to_owned()))?;
        ws.change = change;
        Ok(())
    }

    /// Remove a workspace by name, returning it.
    ///
    /// This drops the registry entry only; the shared op log (and therefore the
    /// change's recorded history) is left intact — undo still tells the truth.
    ///
    /// # Errors
    ///
    /// [`WorkError::UnknownWorkspace`] if no workspace with `name` is registered.
    pub fn remove(&mut self, name: &str) -> Result<Workspace, WorkError> {
        let idx = self
            .workspaces
            .iter()
            .position(|w| w.name == name)
            .ok_or_else(|| WorkError::UnknownWorkspace(name.to_owned()))?;
        Ok(self.workspaces.remove(idx))
    }

    /// Persist the registry to `path` as pretty JSON, crash-atomically.
    ///
    /// The write goes through [`atomic_write`] (temp file → `fsync` → `rename` →
    /// directory `fsync`), so a reader always observes either the complete
    /// previous registry or the complete new one — never a torn file.
    ///
    /// # Errors
    ///
    /// [`WorkError::Decode`] if serialization fails (never expected), or
    /// [`WorkError::Store`] on any filesystem failure.
    ///
    /// [`atomic_write`]: omoplata_store::atomic_write
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), WorkError> {
        let json = serde_json::to_vec_pretty(self).map_err(|e| WorkError::Decode(e.to_string()))?;
        atomic_write(path.as_ref(), &json)?;
        Ok(())
    }

    /// Load a registry from `path`. A missing file yields an empty registry so
    /// callers can create it lazily.
    ///
    /// Because [`save`](Self::save) publishes via an atomic `rename`, `load`
    /// never observes a partially written registry.
    ///
    /// # Errors
    ///
    /// [`WorkError::Io`] on a filesystem failure other than "not found", or
    /// [`WorkError::Decode`] if the file is not valid registry JSON.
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

    /// Perform a **locked, crash-atomic read-modify-write** on the repository's
    /// workspace registry, mirroring [`OpLog::mutate_locked`].
    ///
    /// Acquires the repository's exclusive advisory lock, loads the registry,
    /// runs `f`, saves it atomically, and releases the lock — all as one
    /// critical section, so two concurrent `omo` processes serialize and neither
    /// loses the other's registry update. `f`'s return value is passed back once
    /// the registry has been persisted.
    ///
    /// # Errors
    ///
    /// [`WorkError::Store`] if the lock cannot be acquired, any error `f`
    /// returns, or [`WorkError::Io`]/[`WorkError::Decode`] from the load/save.
    ///
    /// [`OpLog::mutate_locked`]: crate::OpLog::mutate_locked
    pub fn mutate_locked<F, T>(repo: &Repository, f: F) -> Result<T, WorkError>
    where
        F: FnOnce(&mut WorkspaceRegistry) -> Result<T, WorkError>,
    {
        // Held for the whole load -> mutate -> save critical section; released on
        // drop (and, inherently, on process death).
        let _guard = repo.lock()?;
        let path = Self::path_in(repo);
        let mut registry = WorkspaceRegistry::load(&path)?;
        let out = f(&mut registry)?;
        registry.save(&path)?;
        Ok(out)
    }
}

/// Recursively **snapshot** a working directory into an omoplata [`Tree`],
/// storing every blob and subtree in `repo`'s object store and returning the
/// root tree's [`ObjectId`] (§5.1).
///
/// The control directories (`.omoplata`, `.git`) are never descended into.
/// Regular files become blobs; subdirectories become subtrees. Because
/// [`Tree`] keeps its entries sorted, the resulting tree id is independent of
/// directory-iteration order — the same working-copy content always yields the
/// same commit id (content-addressed determinism).
///
/// Executable files and symlinks are recorded as such ([`EntryKind`], ADR-0031);
/// a symlink is never followed. Sockets, devices and other special files are
/// skipped.
///
/// Every file is taken as plain content. Use [`snapshot_onto`] for a working copy
/// that has a previous tree, which may hold checked-out conflicts.
///
/// # Errors
///
/// [`WorkError::Io`] if the directory cannot be read or a file cannot be read,
/// or [`WorkError::Store`] if an object cannot be written.
pub fn snapshot(repo: &Repository, dir: &Path) -> Result<ObjectId, WorkError> {
    snapshot_onto(repo, dir, None)
}

/// [`snapshot`] a working copy that was checked out from the tree `previous`.
///
/// A checkout writes a conflict as a marker block. Only a file `previous` says
/// is conflicted has its markers read back ([`FileTerm::reread`]); in every
/// other file they are text. A conflicted file moved without edits is
/// recognized at its new path by its content, once its old path is gone.
///
/// Where the filesystem cannot represent an executable bit or a symlink (as on
/// Windows), a file keeps the kind it has in `previous`, so a snapshot there
/// does not strip kinds from files nobody touched.
///
/// # Errors
///
/// As [`snapshot`], plus [`WorkError::Store`] if `previous` cannot be read, and
/// [`WorkError::HalfResolved`] for a conflicted file whose markers no longer
/// form blocks. Recording that one as plain text would silently turn the
/// conflict into content.
pub fn snapshot_onto(
    repo: &Repository,
    dir: &Path,
    previous: Option<&ObjectId>,
) -> Result<ObjectId, WorkError> {
    // Every blob and tree of the snapshot goes into one pack, published (and
    // made durable) at once when the batch commits (ADR-0024).
    let mut batch = repo.batch();
    let scan = Scan {
        repo,
        kinds: KindReader::new(dir),
        conflicts: match previous {
            Some(tree) => PriorConflicts::load(repo, dir, tree)?,
            None => PriorConflicts::default(),
        },
    };
    let tree = scan.tree(&mut batch, dir, "", previous)?;
    let id = batch.write(&Object::Tree(tree))?;
    batch.commit()?;
    Ok(id)
}

/// The conflicts of the tree a working copy came from.
#[derive(Default)]
struct PriorConflicts {
    /// Every file of that tree, as recorded.
    files: TreeFiles,
    by_path: HashMap<String, FileTerm>,
    /// Conflicted files that are gone from the working copy, by the bytes a
    /// checkout wrote for them: a new file with those bytes is one, moved.
    gone: HashMap<Vec<u8>, FileTerm>,
}

impl PriorConflicts {
    fn load(repo: &Repository, dir: &Path, tree: &ObjectId) -> Result<Self, WorkError> {
        let legacy = LegacyValues::load(repo);
        let old: HashSet<&str> = legacy.paths().collect();
        let mut out = Self {
            files: flatten_tree(repo, tree)?,
            ..Self::default()
        };
        for (path, file) in &out.files {
            if !file.kind.is_conflicted() && !old.contains(path.as_str()) {
                continue;
            }
            let term = read_term(repo, file)?.map(|term| legacy.lift(path, term));
            let Some(term) = term.filter(FileTerm::is_conflicted) else {
                continue;
            };
            if std::fs::symlink_metadata(dir.join(path)).is_err() {
                out.gone.insert(term.render().into_bytes(), term.clone());
            }
            out.by_path.insert(path.clone(), term);
        }
        Ok(out)
    }

    /// The entry and object to store for a file of `kind` found at `path`
    /// holding `bytes`.
    fn object_for(
        &self,
        path: &str,
        kind: EntryKind,
        bytes: Vec<u8>,
    ) -> Result<(EntryKind, Object), WorkError> {
        let blob = Blob::new(bytes);
        let plain = Object::Blob(blob.clone());
        if !kind.is_regular_file() || self.by_path.is_empty() {
            return Ok((kind, plain));
        }
        // An untouched file is what it was, whatever it looks like. That also
        // keeps a checkout of a tree older than ADR-0032 from looking edited.
        if self.files.get(path).is_some_and(|f| f.id == plain.id()) {
            return Ok((kind, plain));
        }
        if let Some(term) = self.gone.get(blob.bytes()) {
            return Ok(term_object(kind, term.clone()));
        }
        if let (Some(term), Ok(text)) = (self.by_path.get(path), std::str::from_utf8(blob.bytes()))
        {
            let term = term.reread(text).map_err(|_| WorkError::HalfResolved {
                path: path.to_owned(),
            })?;
            return Ok(term_object(kind, term));
        }
        Ok((kind, plain))
    }
}

/// One walk over a working directory.
struct Scan<'a> {
    repo: &'a Repository,
    kinds: KindReader,
    conflicts: PriorConflicts,
}

impl Scan<'_> {
    /// Build (but do not persist as the root) the [`Tree`] for one directory
    /// level, staging all contained blobs and subtrees in `batch`. `prefix` is
    /// the directory's path in the snapshot, empty or ending in `/`, and
    /// `previous` the tree it was checked out from, if any.
    fn tree(
        &self,
        batch: &mut ObjectBatch<'_>,
        dir: &Path,
        prefix: &str,
        previous: Option<&ObjectId>,
    ) -> Result<Tree, WorkError> {
        let previous = match previous.map(|id| self.repo.read_object(id)).transpose()? {
            Some(Object::Tree(tree)) => tree,
            _ => Tree::new(),
        };
        let mut tree = Tree::new();
        let entries = std::fs::read_dir(dir).map_err(|source| WorkError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| WorkError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                // Non-UTF-8 names have no representable tree-entry name; skip them.
                continue;
            };
            if CONTROL_NAMES.contains(&name) || name.starts_with(PROBE_PREFIX) {
                continue;
            }
            let path = entry.path();
            let file_type = entry.file_type().map_err(|source| WorkError::Io {
                path: path.clone(),
                source,
            })?;
            let before = previous.get(name);
            let (kind, id) = if file_type.is_dir() {
                let before = before.filter(|e| e.kind == EntryKind::Tree).map(|e| &e.id);
                let subtree = self.tree(batch, &path, &format!("{prefix}{name}/"), before)?;
                (EntryKind::Tree, batch.write(&Object::Tree(subtree))?)
            } else {
                let before = before.map(|e| e.kind.with_conflicts(false));
                let Some((kind, bytes)) = self.kinds.read(&path, file_type, before)? else {
                    continue; // a socket or device: nothing to record
                };
                let path = format!("{prefix}{name}");
                let (kind, object) = self.conflicts.object_for(&path, kind, bytes)?;
                (kind, batch.write(&object)?)
            };
            tree.insert(name, kind, id)
                .map_err(|e| WorkError::Content(format!("invalid entry name {name:?}: {e}")))?;
        }
        Ok(tree)
    }
}

/// **Materialize** (checkout) a snapshot tree into a working directory: remove
/// the existing tracked content and write the tree's content back out, so the
/// directory exactly reflects `tree` afterward (§5.1).
///
/// The control directories (`.omoplata`, `.git`) at the top level are never
/// touched. Everything else under `dir` is removed and then re-created from the
/// tree, so files present in `dir` but absent from `tree` are deleted (a true
/// checkout, not a merge). `tree` is the [`ObjectId`] of a stored [`Tree`]
/// object.
///
/// Executable files get their executable bit and symlinks are created as
/// symlinks (as text files holding the target where the platform has none).
///
/// # Errors
///
/// [`WorkError::Store`] if the tree or a referenced object cannot be read,
/// [`WorkError::Content`] if `tree` is not a tree object or holds an entry named
/// like a control directory, or [`WorkError::Io`] on any filesystem failure.
pub fn materialize(repo: &Repository, tree: &ObjectId, dir: &Path) -> Result<(), WorkError> {
    remove_working_content(dir)?;
    write_tree_into(repo, tree, dir)
}

/// Remove every top-level entry of `dir` except the control directories.
fn remove_working_content(dir: &Path) -> Result<(), WorkError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(WorkError::Io {
                path: dir.to_path_buf(),
                source,
            })
        }
    };
    for entry in entries {
        let entry = entry.map_err(|source| WorkError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| CONTROL_NAMES.contains(&n)) {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| WorkError::Io {
            path: path.clone(),
            source,
        })?;
        let result = if file_type.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            // Windows removes a link to a directory as a directory.
            std::fs::remove_file(&path).or_else(|e| {
                if cfg!(windows) && file_type.is_symlink() {
                    std::fs::remove_dir(&path)
                } else {
                    Err(e)
                }
            })
        };
        result.map_err(|source| WorkError::Io { path, source })?;
    }
    Ok(())
}

/// Whether `name` could name a control directory on some filesystem: compared
/// without case (macOS, Windows) and without trailing dots and spaces, which
/// Windows drops.
fn is_control_name(name: &str) -> bool {
    let name = name.trim_end_matches(['.', ' ']);
    CONTROL_NAMES.iter().any(|c| c.eq_ignore_ascii_case(name))
}

/// Write the [`Tree`] identified by `tree` into `dir`, creating files and
/// subdirectories.
fn write_tree_into(repo: &Repository, tree: &ObjectId, dir: &Path) -> Result<(), WorkError> {
    let object = repo.read_object(tree)?;
    let Object::Tree(tree) = object else {
        return Err(WorkError::Content(format!("{tree} is not a tree object")));
    };
    std::fs::create_dir_all(dir).map_err(|source| WorkError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in tree.entries() {
        // A tree that came from elsewhere must not plant files where git or omo
        // would trust them: an executable `.git/hooks/post-commit` would run.
        if is_control_name(&entry.name) {
            return Err(WorkError::Content(format!(
                "refusing to check out {:?}: that name is reserved",
                entry.name
            )));
        }
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Blob | EntryKind::Executable | EntryKind::Symlink => {
                let object = repo.read_object(&entry.id)?;
                let Object::Blob(blob) = object else {
                    return Err(WorkError::Content(format!(
                        "entry {} claims {} but stored object is not a blob",
                        entry.name,
                        entry.kind.as_str()
                    )));
                };
                write_file(&path, entry.kind, blob.bytes())?;
            }
            EntryKind::Tree => {
                refuse_symlink_at(&path)?;
                write_tree_into(repo, &entry.id, &path)?;
            }
            EntryKind::Conflict | EntryKind::ConflictExecutable => {
                let Object::Conflict(term) = repo.read_object(&entry.id)? else {
                    return Err(WorkError::Content(format!(
                        "entry {} claims a conflict but stored object is not one",
                        entry.name
                    )));
                };
                write_file(&path, entry.kind, term.render().as_bytes())?;
            }
        }
    }
    Ok(())
}

/// Whether a workspace's working directory has uncommitted changes relative to
/// `expected` — the commit its current-change tip records (`None` if the change
/// has never been committed, in which case the directory is expected to be
/// empty of tracked content).
///
/// Returns the current snapshot's [`CommitId`] alongside the dirty verdict so a
/// caller can report it. A directory is **clean** iff its snapshot equals the
/// expected tip.
///
/// # Errors
///
/// Propagates [`snapshot_onto`]'s errors.
pub fn is_dirty(
    repo: &Repository,
    dir: &Path,
    expected: Option<&CommitId>,
) -> Result<(bool, CommitId), WorkError> {
    let current = CommitId::new(snapshot_onto(repo, dir, tree_of(expected).as_ref())?.to_string());
    let expected = match expected {
        Some(tip) => tip.clone(),
        None => {
            // No recorded tip: the clean baseline is the empty tree.
            let empty = repo.write_object(&Object::Tree(Tree::new()))?;
            CommitId::new(empty.to_string())
        }
    };
    Ok((current != expected, current))
}

/// The tree a commit id names (in omoplata a commit is its snapshot tree).
fn tree_of(commit: Option<&CommitId>) -> Option<ObjectId> {
    commit.and_then(|c| c.as_str().parse().ok())
}

/// Auto-snapshot a workspace's working copy into a new commit if dirty (§5.1, P4).
///
/// If the working directory has uncommitted changes compared to `ws.change`'s tip,
/// snapshots the working directory into an omoplata tree commit, advances
/// `ws.change`'s tip in the op log, and appends a `Commit` op. Returns `(CommitId, bool)`
/// where `bool` is `true` if a new snapshot commit was created.
pub fn auto_snapshot(
    repo: &Repository,
    oplog: &mut OpLog,
    ws: &Workspace,
) -> Result<(CommitId, bool), WorkError> {
    let current_tip = oplog.refs_now().get(ws.change.as_str()).cloned();
    let (dirty, current_commit) = is_dirty(repo, &ws.working_dir, current_tip.as_ref())?;
    if dirty {
        // `is_dirty` just stored this snapshot; its id is the new commit.
        let new_commit = current_commit;
        let msg = format!("auto-snapshot workspace {}", ws.name);
        oplog.append(
            OpKind::Commit {
                workspace: ws.name.clone(),
                change: ws.change.clone(),
                parent: current_tip,
                tree: new_commit.clone(),
                message: Some(msg.clone()),
            },
            Some(msg),
        );
        Ok((new_commit, true))
    } else {
        Ok((current_commit, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, content: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn conflicted(repo: &Repository, path: &str) -> ObjectId {
        use omoplata_algebra::{ConflictTerm, FileLine};
        let text = |s: &str| FileLine::Text(s.to_owned());
        let term = FileTerm::from_lines(vec![
            text("top"),
            FileLine::Conflict(Box::new(ConflictTerm {
                base: Some(vec![text("o")]),
                left: vec![text("a")],
                right: vec![text("b")],
            })),
            text(""),
        ]);
        let mut files = std::collections::BTreeMap::new();
        files.insert(path.to_owned(), term);
        files.insert("fixture.md".to_owned(), FileTerm::from_text(MARKED));
        crate::tree_files::write_terms(repo, &files).unwrap()
    }

    const MARKED: &str = "top\n<<<<<<< left\nx\n=======\ny\n>>>>>>> right\n";

    #[test]
    fn a_checked_out_conflict_snapshots_back_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let tree = conflicted(&repo, "src/lib.rs");
        let wc = dir.path().join("wc");
        materialize(&repo, &tree, &wc).unwrap();
        let text = std::fs::read_to_string(wc.join("src/lib.rs")).unwrap();
        assert_eq!(text, MARKED.replace('x', "a").replace('y', "b"));
        let tip = CommitId::new(tree.to_string());
        assert!(!is_dirty(&repo, &wc, Some(&tip)).unwrap().0);

        // Editing the fixture never makes it a conflict; editing around the
        // conflict never loses it.
        write(&wc, "fixture.md", &format!("{MARKED}more\n"));
        write(&wc, "src/lib.rs", &text.replace("top", "TOP"));
        let next = snapshot_onto(&repo, &wc, Some(&tree)).unwrap();
        let files = crate::read_terms(&repo, &next).unwrap();
        assert!(!files["fixture.md"].is_conflicted());
        assert_eq!(files["src/lib.rs"].conflicts().count(), 1);

        // Moving it keeps it; resolving it leaves plain text.
        std::fs::remove_dir_all(wc.join("src")).unwrap();
        write(&wc, "moved.rs", &text);
        let moved = snapshot_onto(&repo, &wc, Some(&tree)).unwrap();
        assert!(crate::read_terms(&repo, &moved).unwrap()["moved.rs"].is_conflicted());
        write(&wc, "moved.rs", "top\na\n");
        let resolved = snapshot_onto(&repo, &wc, Some(&moved)).unwrap();
        assert!(!crate::read_terms(&repo, &resolved).unwrap()["moved.rs"].is_conflicted());
    }

    #[test]
    fn a_clean_file_that_equals_a_rendered_conflict_stays_clean() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let wc = dir.path().join("wc");
        materialize(&repo, &conflicted(&repo, "lib.rs"), &wc).unwrap();
        let text = std::fs::read_to_string(wc.join("lib.rs")).unwrap();
        let mut files = crate::read_terms(&repo, &conflicted(&repo, "lib.rs")).unwrap();
        files.insert("same.md".to_owned(), FileTerm::from_text(&text));
        let tree = crate::tree_files::write_terms(&repo, &files).unwrap();
        write(&wc, "same.md", &text);
        assert_eq!(snapshot_onto(&repo, &wc, Some(&tree)).unwrap(), tree);
        // Not even a new copy, while the conflict is still in its place, or
        // the untouched file once the conflict is deleted.
        write(&wc, "copy.md", &text);
        let next = snapshot_onto(&repo, &wc, Some(&tree)).unwrap();
        assert!(!crate::read_terms(&repo, &next).unwrap()["copy.md"].is_conflicted());
        std::fs::remove_file(wc.join("copy.md")).unwrap();
        std::fs::remove_file(wc.join("lib.rs")).unwrap();
        let next = snapshot_onto(&repo, &wc, Some(&tree)).unwrap();
        assert!(!crate::read_terms(&repo, &next).unwrap()["same.md"].is_conflicted());
    }

    #[test]
    fn a_conflict_from_an_older_version_survives_edits_too() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let old = "{\n    <<<<<<< left\na\n=======\nb\n>>>>>>> right\n}\n";
        let files = [("lib.rs".to_owned(), FileTerm::from_text(old))].into();
        let tree = crate::tree_files::write_terms(&repo, &files).unwrap();
        let record = crate::provenance::ConflictProvenance {
            queue: "trunk".into(),
            path: "lib.rs".into(),
            definition: None,
            change: "ws/a".into(),
            base: None,
            onto: vec!["a".into()],
            mine: vec!["b".into()],
            in_tree: false,
        };
        crate::provenance::save_provenance(&repo, &record).unwrap();
        let wc = dir.path().join("wc");
        materialize(&repo, &tree, &wc).unwrap();
        // Untouched, it is not an edit.
        assert_eq!(snapshot_onto(&repo, &wc, Some(&tree)).unwrap(), tree);
        write(&wc, "lib.rs", &old.replace("\na\n", "\na2\n"));
        let next = snapshot_onto(&repo, &wc, Some(&tree)).unwrap();
        let read = crate::read_terms(&repo, &next).unwrap();
        assert_eq!(
            read["lib.rs"].render(),
            "{\n<<<<<<< left\n    a2\n=======\n    b\n>>>>>>> right\n}\n"
        );
        assert!(read["lib.rs"].is_conflicted());
        write(&wc, "lib.rs", &old.replace("=======\n", ""));
        let err = snapshot_onto(&repo, &wc, Some(&tree)).unwrap_err();
        assert!(matches!(err, WorkError::HalfResolved { .. }));
    }

    #[test]
    fn a_half_resolved_file_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let tree = conflicted(&repo, "lib.rs");
        let wc = dir.path().join("wc");
        materialize(&repo, &tree, &wc).unwrap();
        write(&wc, "lib.rs", "top\n<<<<<<< left\na\nb\n");
        let err = snapshot_onto(&repo, &wc, Some(&tree)).unwrap_err();
        assert!(matches!(&err, WorkError::HalfResolved { path } if path == "lib.rs"));
        // The same text in a file that never was conflicted is just text.
        assert!(snapshot(&repo, &wc).is_ok());
    }

    #[test]
    fn snapshot_is_content_addressed_and_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let wc = dir.path().join("wc");
        write(&wc, "a.txt", "alpha");
        write(&wc, "sub/b.txt", "beta");

        let id1 = snapshot(&repo, &wc).unwrap();
        let id2 = snapshot(&repo, &wc).unwrap();
        assert_eq!(id1, id2, "same content must snapshot to the same tree id");

        // A change to content changes the id.
        write(&wc, "a.txt", "ALPHA");
        let id3 = snapshot(&repo, &wc).unwrap();
        assert_ne!(id1, id3);
    }

    #[test]
    fn snapshot_skips_control_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let wc = dir.path().join("wc");
        write(&wc, "keep.txt", "x");
        // A nested `.omoplata` and `.git` must be ignored.
        write(&wc, ".omoplata/objects/xx", "junk");
        write(&wc, ".git/HEAD", "ref: refs/heads/main");

        let id = snapshot(&repo, &wc).unwrap();
        let Object::Tree(tree) = repo.read_object(&id).unwrap() else {
            panic!("expected tree");
        };
        assert_eq!(tree.entries().len(), 1);
        assert_eq!(tree.entries()[0].name, "keep.txt");
    }

    #[test]
    fn materialize_round_trips_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let src = dir.path().join("src");
        write(&src, "top.txt", "top");
        write(&src, "nested/deep.txt", "deep");
        let id = snapshot(&repo, &src).unwrap();

        let dst = dir.path().join("dst");
        materialize(&repo, &id, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("top.txt")).unwrap(), "top");
        assert_eq!(
            std::fs::read_to_string(dst.join("nested/deep.txt")).unwrap(),
            "deep"
        );
        // Re-snapshotting the materialized copy yields the same id.
        assert_eq!(snapshot(&repo, &dst).unwrap(), id);
    }

    #[test]
    fn materialize_removes_files_absent_from_target() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let wc = dir.path().join("wc");
        write(&wc, "first.txt", "one");
        let first = snapshot(&repo, &wc).unwrap();

        write(&wc, "second.txt", "two");
        let _second = snapshot(&repo, &wc).unwrap();
        assert!(wc.join("second.txt").exists());

        // Checking out the first snapshot must delete second.txt.
        materialize(&repo, &first, &wc).unwrap();
        assert!(wc.join("first.txt").exists());
        assert!(!wc.join("second.txt").exists());
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).unwrap().permissions().mode()
    }

    #[cfg(unix)]
    #[test]
    fn executables_and_symlinks_round_trip() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let src = dir.path().join("src");
        write(&src, "bin/run.sh", "#!/bin/sh\n");
        write(&src, "plain.txt", "p");
        std::fs::set_permissions(
            src.join("bin/run.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("plain.txt", src.join("link")).unwrap();
        symlink("no/such/file", src.join("dangling")).unwrap();
        symlink("bin", src.join("dirlink")).unwrap();
        let id = snapshot(&repo, &src).unwrap();

        let dst = dir.path().join("dst");
        materialize(&repo, &id, &dst).unwrap();
        assert_ne!(mode_of(&dst.join("bin/run.sh")) & 0o100, 0);
        assert_eq!(mode_of(&dst.join("plain.txt")) & 0o111, 0);
        for (link, target) in [
            ("link", "plain.txt"),
            ("dangling", "no/such/file"),
            ("dirlink", "bin"),
        ] {
            assert_eq!(
                std::fs::read_link(dst.join(link)).unwrap(),
                Path::new(target)
            );
        }
        assert_eq!(snapshot(&repo, &dst).unwrap(), id);

        // chmod and retargeting a link are changes like any other.
        let tip = CommitId::new(id.to_string());
        std::fs::set_permissions(
            dst.join("plain.txt"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(is_dirty(&repo, &dst, Some(&tip)).unwrap().0);
        materialize(&repo, &id, &dst).unwrap();
        assert!(!is_dirty(&repo, &dst, Some(&tip)).unwrap().0);
        std::fs::remove_file(dst.join("link")).unwrap();
        symlink("elsewhere", dst.join("link")).unwrap();
        assert!(is_dirty(&repo, &dst, Some(&tip)).unwrap().0);
        // A checkout over a symlinked directory removes the link, not its target.
        materialize(&repo, &id, &src).unwrap();
        assert!(src.join("bin/run.sh").is_file());
    }

    #[test]
    fn a_tree_cannot_plant_files_in_a_control_directory() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let hook = repo.write_blob(b"#!/bin/sh\n".to_vec()).unwrap();
        for name in [".git", ".GIT", ".git.", ".omoplata"] {
            let mut inner = Tree::new();
            inner
                .insert("post-commit", EntryKind::Executable, hook.clone())
                .unwrap();
            let inner = repo.write_object(&Object::Tree(inner)).unwrap();
            let mut root = Tree::new();
            root.insert(name, EntryKind::Tree, inner).unwrap();
            let root = repo.write_object(&Object::Tree(root)).unwrap();
            let wc = dir.path().join("wc");
            let err = materialize(&repo, &root, &wc).unwrap_err();
            assert!(err.to_string().contains("reserved"), "{err}");
            assert!(!wc.join(name).exists());
        }
    }

    #[test]
    fn registry_add_list_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let path = WorkspaceRegistry::path_in(&repo);

        let mut reg = WorkspaceRegistry::new();
        reg.add("w1", PathBuf::from("/tmp/w1")).unwrap();
        reg.add("w2", PathBuf::from("/tmp/w2")).unwrap();
        assert!(reg.add("w1", PathBuf::from("/tmp/other")).is_err());
        reg.save(&path).unwrap();

        let loaded = WorkspaceRegistry::load(&path).unwrap();
        assert_eq!(loaded, reg);
        assert_eq!(loaded.workspaces().len(), 2);
        assert_eq!(loaded.get("w1").unwrap().change, ChangeId::new("ws/w1"));

        let mut reg = loaded;
        reg.remove("w1").unwrap();
        assert!(reg.get("w1").is_none());
        assert!(reg.remove("w1").is_err());
    }

    #[test]
    fn mutate_locked_persists_registry() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        WorkspaceRegistry::mutate_locked(&repo, |reg| {
            reg.add("w1", PathBuf::from("/tmp/w1"))?;
            Ok(())
        })
        .unwrap();
        let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo)).unwrap();
        assert_eq!(reg.workspaces().len(), 1);
    }

    #[test]
    fn is_dirty_detects_uncommitted_change() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let wc = dir.path().join("wc");
        write(&wc, "a.txt", "one");
        let tip = CommitId::new(snapshot(&repo, &wc).unwrap().to_string());

        // Matching the recorded tip: clean.
        let (dirty, _) = is_dirty(&repo, &wc, Some(&tip)).unwrap();
        assert!(!dirty);

        // Edit without committing: dirty.
        write(&wc, "a.txt", "two");
        let (dirty, _) = is_dirty(&repo, &wc, Some(&tip)).unwrap();
        assert!(dirty);
    }
}
