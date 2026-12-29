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
//! op-log entry ([`OpKind::Commit`] / [`OpKind::Switch`]). Files `.gitignore`
//! excludes stay out of it ([`snapshot_workspace`], ADR-0030).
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

use std::path::{Path, PathBuf};

use omoplata_identity::{ChangeId, CommitId};
use omoplata_store::{
    atomic_write, Blob, EntryKind, Object, ObjectBatch, ObjectId, Repository, Tree,
};
use serde::{Deserialize, Serialize};

use crate::error::WorkError;
use crate::file_kind::{remove_file, remove_left_probe, write_file, KindReader, PROBE_PREFIX};
use crate::ignore_rules::{by_file_type, Level, Treatment};
use crate::oplog::{OpKind, OpLog};
use crate::prior_conflicts::PriorConflicts;
use crate::tree_files::{flatten_tree, term_object};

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

/// Recursively **snapshot** a directory into an omoplata [`Tree`], storing every
/// blob and subtree in `repo`'s object store and returning the root tree's
/// [`ObjectId`] (§5.1).
///
/// This records every file, ignored or not, so it suits trees omoplata wrote
/// itself (a reconciled or resolved head). For a user's working copy use
/// [`snapshot_workspace`], which applies the ignore rules.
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
/// Every file is taken as plain content. Use [`snapshot_workspace`] for a working copy
/// that has a previous tree, which may hold checked-out conflicts.
///
/// # Errors
///
/// [`WorkError::Io`] if the directory cannot be read or a file cannot be read,
/// or [`WorkError::Store`] if an object cannot be written.
pub fn snapshot(repo: &Repository, dir: &Path) -> Result<ObjectId, WorkError> {
    snapshot_root(repo, dir, None, PriorConflicts::default())
}

/// **Snapshot** a workspace's working copy, leaving out ignored files
/// (ADR-0030).
///
/// Works like [`snapshot`], except that a file excluded by a `.gitignore` in
/// `dir` or below is left out unless `tracked` — the tip the working copy was
/// last recorded as — already holds it. Pass `None` for a change with no tip.
///
/// Where the filesystem cannot represent an executable bit or a symbolic link
/// (as on Windows), a file keeps the kind it has in `tracked` (ADR-0031).
///
/// A checkout writes a conflict as a marker block. Only a file `tracked` says is
/// conflicted has its markers read back ([`omoplata_algebra::FileTerm::reread`]); in every other
/// file they are text. A conflicted file moved without edits is recognized at
/// its new path by its content, once its old path is gone (ADR-0032).
///
/// # Errors
///
/// [`snapshot`]'s errors, plus [`WorkError::Content`] if `tracked` is not an
/// object id, [`WorkError::Store`] if its tree cannot be read, and
/// [`WorkError::HalfResolved`] for a conflicted file whose markers no longer form
/// blocks. Recording that one as plain text would silently turn the conflict
/// into content.
pub fn snapshot_workspace(
    repo: &Repository,
    dir: &Path,
    tracked: Option<&CommitId>,
) -> Result<ObjectId, WorkError> {
    let (conflicts, tracked) = match tracked_tree(repo, tracked)? {
        Some((id, tree)) => {
            let is_gone = |path: &str| std::fs::symlink_metadata(dir.join(path)).is_err();
            let conflicts = PriorConflicts::new(repo, flatten_tree(repo, &id)?, is_gone)?;
            (conflicts, Some(tree))
        }
        None => (PriorConflicts::default(), None),
    };
    let level = Level::root(dir, tracked)?;
    snapshot_root(repo, dir, Some(&level), conflicts)
}

/// The tree a change's `tip` records, if it has one.
fn tracked_tree(
    repo: &Repository,
    tip: Option<&CommitId>,
) -> Result<Option<(ObjectId, Tree)>, WorkError> {
    let Some(tip) = tip else {
        return Ok(None);
    };
    let id: ObjectId = tip
        .as_str()
        .parse()
        .map_err(|_| WorkError::Content(format!("tip {tip} is not an object id")))?;
    match repo.read_object(&id)? {
        Object::Tree(tree) => Ok(Some((id, tree))),
        // A change can also be a single text document (see `autorebase`),
        // which tracks no paths.
        Object::Blob(_) | Object::Conflict(_) => Ok(None),
    }
}

fn snapshot_root(
    repo: &Repository,
    dir: &Path,
    level: Option<&Level<'_>>,
    conflicts: PriorConflicts,
) -> Result<ObjectId, WorkError> {
    // Every blob and tree of the snapshot goes into one pack, published (and
    // made durable) at once when the batch commits (ADR-0024).
    let mut batch = repo.batch();
    let scan = Scan {
        repo,
        kinds: KindReader::new(dir),
        conflicts,
    };
    let (tree, _) = scan.tree(&mut batch, dir, "", level)?;
    let id = batch.write(&Object::Tree(tree))?;
    batch.commit()?;
    Ok(id)
}

/// One walk over a working directory.
struct Scan<'a> {
    repo: &'a Repository,
    kinds: KindReader,
    conflicts: PriorConflicts,
}

impl Scan<'_> {
    /// Stage the file of `kind` found at `path` in the snapshot, holding
    /// `bytes`.
    fn file(
        &self,
        batch: &mut ObjectBatch<'_>,
        path: &str,
        kind: EntryKind,
        bytes: Vec<u8>,
    ) -> Result<(EntryKind, ObjectId), WorkError> {
        let blob = Blob::new(bytes);
        let plain = Object::Blob(blob.clone());
        if kind.is_regular_file() {
            let text = || Ok(std::str::from_utf8(blob.bytes()).ok().map(str::to_owned));
            if let Some(term) = self.conflicts.recognize(path, &plain.id(), text)? {
                let (kind, object) = term_object(kind, term);
                return Ok((kind, batch.write(&object)?));
            }
        }
        Ok((kind, batch.write(&plain)?))
    }

    /// Build (but do not persist as the root) the [`Tree`] for one directory level,
    /// staging all contained blobs and subtrees in `batch`. `prefix` is the
    /// directory's path in the snapshot, empty or ending in `/`. With a `level`,
    /// the ignore rules decide what is recorded; without one, everything is. Also
    /// returns whether anything below `dir` was withheld.
    fn tree(
        &self,
        batch: &mut ObjectBatch<'_>,
        dir: &Path,
        prefix: &str,
        level: Option<&Level<'_>>,
    ) -> Result<(Tree, bool), WorkError> {
        let mut tree = Tree::new();
        let mut withheld = false;
        for entry in read_entries(dir)? {
            let name = entry.file_name();
            let Some(name) = recordable_name(&name) else {
                if prefix.is_empty() {
                    remove_left_probe(&entry);
                }
                withheld = true;
                continue;
            };
            let path = entry.path();
            let file_type = entry.file_type().map_err(io_at(&path))?;
            let treatment = level.map_or_else(
                || by_file_type(file_type),
                |l| l.treatment(name, &entry, file_type),
            );
            let (kind, id) = match treatment {
                Treatment::Withhold => {
                    withheld = true;
                    continue;
                }
                Treatment::Dir => {
                    let below = level.map(|l| l.enter(self.repo, name, &path)).transpose()?;
                    let (subtree, sub_withheld) =
                        self.tree(batch, &path, &format!("{prefix}{name}/"), below.as_ref())?;
                    withheld |= sub_withheld;
                    if below.is_some_and(|l| l.drops(&subtree, sub_withheld)) {
                        withheld = true;
                        continue;
                    }
                    (EntryKind::Tree, batch.write(&Object::Tree(subtree))?)
                }
                Treatment::File => {
                    let previous = level.and_then(|l| l.tracked_entry(name)).map(|(k, _)| k);
                    let previous = previous.map(|kind| kind.with_conflicts(false));
                    let (kind, bytes) = self.kinds.read(&path, file_type, previous)?;
                    let path = format!("{prefix}{name}");
                    self.file(batch, &path, kind, bytes)?
                }
            };
            tree.insert(name, kind, id)
                .map_err(|e| WorkError::Content(format!("invalid entry name {name:?}: {e}")))?;
        }
        Ok((tree, withheld))
    }
}

/// The entries of `dir`.
fn read_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>, WorkError> {
    std::fs::read_dir(dir)
        .and_then(Iterator::collect)
        .map_err(io_at(dir))
}

/// `name` if a snapshot can record it: valid UTF-8 (a tree entry name is a
/// string), not a control directory, and not a scan's own probe file.
fn recordable_name(name: &std::ffi::OsStr) -> Option<&str> {
    name.to_str()
        .filter(|n| !CONTROL_NAMES.contains(n) && !n.starts_with(PROBE_PREFIX))
}

/// Attach `path` to an I/O error.
pub(crate) fn io_at(path: &Path) -> impl Fn(std::io::Error) -> WorkError + '_ {
    |source| WorkError::Io {
        path: path.to_path_buf(),
        source,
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
/// Executable files get their executable bit, and symbolic links are created as
/// links (as text files holding the target where the platform has none).
///
/// # Errors
///
/// [`WorkError::Store`] if the tree or a referenced object cannot be read,
/// [`WorkError::Content`] if `tree` is not a tree object or holds a reserved
/// name (`.git`, `.omoplata`), or [`WorkError::Io`] on any filesystem failure.
pub fn materialize(repo: &Repository, tree: &ObjectId, dir: &Path) -> Result<(), WorkError> {
    check_target(repo, tree)?;
    remove_working_content(dir)?;
    write_tree_into(repo, tree, dir)
}

/// **Check out** `target` over a workspace whose working copy was last recorded
/// as `tracked`, keeping the files a snapshot would leave out (ADR-0030).
///
/// Unlike [`materialize`], this deletes only what [`snapshot_workspace`]
/// records, so build output and local configuration stay on disk.
/// The exception is a leftover whose path `target` needs, which is replaced.
///
/// # Errors
///
/// [`materialize`]'s errors, plus [`WorkError::Content`] if `tracked` is not an
/// object id.
pub fn checkout(
    repo: &Repository,
    target: &ObjectId,
    dir: &Path,
    tracked: Option<&CommitId>,
) -> Result<(), WorkError> {
    // Read the target first, so a bad id leaves the working copy alone.
    check_target(repo, target)?;
    if dir.exists() {
        let level = Level::root(dir, tracked_tree(repo, tracked)?.map(|(_, tree)| tree))?;
        remove_recorded(repo, dir, &level)?;
    }
    write_tree_into(repo, target, dir)
}

/// Check that `tree` can be checked out, before anything on disk is touched.
///
/// A tree that came from elsewhere must not put files where git or omo would
/// trust them: an executable `.git/hooks/post-commit` would run.
fn check_target(repo: &Repository, tree: &ObjectId) -> Result<(), WorkError> {
    let Object::Tree(entries) = repo.read_object(tree)? else {
        return Err(WorkError::Content(format!("{tree} is not a tree object")));
    };
    for entry in entries.entries() {
        if is_control_name(&entry.name) {
            return Err(WorkError::Content(format!(
                "refusing to check out {:?}: that name is reserved",
                entry.name
            )));
        }
        if entry.kind == EntryKind::Tree {
            check_target(repo, &entry.id)?;
        }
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

/// Remove what a workspace snapshot of `dir` records, and the directories that
/// leaves empty. Returns whether anything is left in `dir`.
fn remove_recorded(repo: &Repository, dir: &Path, level: &Level<'_>) -> Result<bool, WorkError> {
    let mut left = false;
    for entry in read_entries(dir)? {
        let name = entry.file_name();
        let Some(name) = recordable_name(&name) else {
            left = true;
            continue;
        };
        let path = entry.path();
        let file_type = entry.file_type().map_err(io_at(&path))?;
        match level.treatment(name, &entry, file_type) {
            Treatment::Withhold => left = true,
            Treatment::File => remove_file(&path).map_err(io_at(&path))?,
            Treatment::Dir => {
                if remove_recorded(repo, &path, &level.enter(repo, name, &path)?)? {
                    left = true;
                } else {
                    std::fs::remove_dir(&path).map_err(io_at(&path))?;
                }
            }
        }
    }
    Ok(left)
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
            remove_file(&path)
        };
        result.map_err(|source| WorkError::Io { path, source })?;
    }
    Ok(())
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
        let path = dir.join(&entry.name);
        clear_path(&path, entry.kind)?;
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
                write_file(&path, entry.kind, blob.bytes()).map_err(io_at(&path))?;
            }
            EntryKind::Tree => {
                write_tree_into(repo, &entry.id, &path)?;
            }
            EntryKind::Conflict | EntryKind::ConflictExecutable => {
                let Object::Conflict(term) = repo.read_object(&entry.id)? else {
                    return Err(WorkError::Content(format!(
                        "entry {} claims a conflict but stored object is not one",
                        entry.name
                    )));
                };
                write_file(&path, entry.kind, term.render().as_bytes()).map_err(io_at(&path))?;
            }
        }
    }
    Ok(())
}

/// Make way for a tree entry at `path`: remove whatever a checkout left there,
/// except a real directory where a directory goes. Writing through a leftover
/// symbolic link would change a file outside the workspace.
fn clear_path(path: &Path, kind: EntryKind) -> Result<(), WorkError> {
    let is_dir = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io_at(path)(source)),
    };
    match (is_dir, kind) {
        (true, EntryKind::Tree) => Ok(()),
        (true, _) => std::fs::remove_dir_all(path).map_err(io_at(path)),
        (false, _) => remove_file(path).map_err(io_at(path)),
    }
}

/// Whether a workspace's working directory has uncommitted changes relative to
/// `expected` — the commit its current-change tip records (`None` if the change
/// has never been committed, in which case the directory is expected to be
/// empty of tracked content).
///
/// Returns the current snapshot's [`CommitId`] alongside the dirty verdict so a
/// caller can report it. A directory is **clean** iff its snapshot equals the
/// expected tip. The snapshot follows the ignore rules, so an ignored file that
/// `expected` does not track never makes a workspace dirty.
///
/// # Errors
///
/// Propagates [`snapshot_workspace`]'s errors.
pub fn is_dirty(
    repo: &Repository,
    dir: &Path,
    expected: Option<&CommitId>,
) -> Result<(bool, CommitId), WorkError> {
    let current = CommitId::new(snapshot_workspace(repo, dir, expected)?.to_string());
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

/// Auto-snapshot a workspace's working copy into a new commit if dirty (§5.1, P4).
///
/// If the working directory has uncommitted changes compared to `ws.change`'s tip,
/// snapshots the working directory into an omoplata tree commit (leaving out
/// ignored files, see [`snapshot_workspace`]), advances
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
        let msg = format!("auto-snapshot workspace {}", ws.name);
        oplog.append(
            OpKind::Commit {
                workspace: ws.name.clone(),
                change: ws.change.clone(),
                parent: current_tip,
                tree: current_commit.clone(),
                message: Some(msg.clone()),
            },
            Some(msg),
        );
    }
    Ok((current_commit, dirty))
}

#[cfg(test)]
mod tests {
    use super::*;
    use omoplata_algebra::FileTerm;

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
        let next = snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap();
        let files = crate::read_terms(&repo, &next).unwrap();
        assert!(!files["fixture.md"].is_conflicted());
        assert_eq!(files["src/lib.rs"].conflicts().count(), 1);

        // Moving it keeps it; resolving it leaves plain text.
        std::fs::remove_dir_all(wc.join("src")).unwrap();
        write(&wc, "moved.rs", &text);
        let moved = snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap();
        assert!(crate::read_terms(&repo, &moved).unwrap()["moved.rs"].is_conflicted());
        write(&wc, "moved.rs", "top\na\n");
        let resolved =
            snapshot_workspace(&repo, &wc, Some(&CommitId::new(moved.to_string()))).unwrap();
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
        assert_eq!(
            snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap(),
            tree
        );
        // Not even a new copy, while the conflict is still in its place, or
        // the untouched file once the conflict is deleted.
        write(&wc, "copy.md", &text);
        let next = snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap();
        assert!(!crate::read_terms(&repo, &next).unwrap()["copy.md"].is_conflicted());
        std::fs::remove_file(wc.join("copy.md")).unwrap();
        std::fs::remove_file(wc.join("lib.rs")).unwrap();
        let next = snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap();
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
        assert_eq!(
            snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap(),
            tree
        );
        write(&wc, "lib.rs", &old.replace("\na\n", "\na2\n"));
        let next = snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap();
        let read = crate::read_terms(&repo, &next).unwrap();
        assert_eq!(
            read["lib.rs"].render(),
            "{\n<<<<<<< left\n    a2\n=======\n    b\n>>>>>>> right\n}\n"
        );
        assert!(read["lib.rs"].is_conflicted());
        write(&wc, "lib.rs", &old.replace("=======\n", ""));
        let err =
            snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap_err();
        assert!(matches!(err, WorkError::HalfResolved { .. }));
    }

    /// Older versions always wrote markers of the usual length, even beside a
    /// line of the file's own that looks like one.
    #[test]
    fn a_conflict_from_an_older_version_is_not_lost_beside_marker_text() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let old = "Title\n=======\n\n<<<<<<< left\na\n=======\nb\n>>>>>>> right\nend\n";
        let files = [("doc.md".to_owned(), FileTerm::from_text(old))].into();
        let tree = crate::tree_files::write_terms(&repo, &files).unwrap();
        let record = crate::provenance::ConflictProvenance {
            queue: "trunk".into(),
            path: "doc.md".into(),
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
        let snap = |tree: &ObjectId| {
            snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string())))
        };
        let conflicted =
            |tree: &ObjectId| crate::read_terms(&repo, tree).unwrap()["doc.md"].is_conflicted();

        // An edit elsewhere, snapshotted twice.
        write(&wc, "doc.md", &old.replace("end", "the end"));
        let next = snap(&tree).unwrap();
        assert!(conflicted(&next));
        let again = snap(&next).unwrap();
        assert!(conflicted(&again));
        // An edit to a side: nothing says which `=======` is whose.
        write(&wc, "doc.md", &old.replace("\na\n", "\na2\n"));
        for prior in [&tree, &again] {
            let err = snap(prior).unwrap_err();
            assert!(matches!(err, WorkError::HalfResolved { .. }));
        }
        // Resolving it works, and the title stays.
        let resolved = "Title\n=======\n\na\nend\n";
        write(&wc, "doc.md", resolved);
        for prior in [&tree, &again] {
            let done = snap(prior).unwrap();
            assert!(!conflicted(&done));
            let read = crate::read_terms(&repo, &done).unwrap();
            assert_eq!(read["doc.md"].render(), resolved);
        }
    }

    #[test]
    fn a_half_resolved_file_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let tree = conflicted(&repo, "lib.rs");
        let wc = dir.path().join("wc");
        materialize(&repo, &tree, &wc).unwrap();
        write(&wc, "lib.rs", "top\n<<<<<<< left\na\nb\n");
        let err =
            snapshot_workspace(&repo, &wc, Some(&CommitId::new(tree.to_string()))).unwrap_err();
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
