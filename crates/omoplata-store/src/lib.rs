//! On-disk repository store for omoplata.
//!
//! Per the design doc's §7 crate table, this crate owns the content-addressed
//! **object store** and the **tree model** over it. [`Repository`] manages the
//! `.omoplata/` control directory and reads and writes objects addressed by a
//! hash-agile [`ObjectId`] (SHA-256 in v1). Single writes go to loose files
//! (`docs/adr/0002-loose-object-store.md`); batches go to packs, and
//! [`Repository::repack`] folds both into one pack
//! (`docs/adr/0024-packed-object-store.md`). Reads look in both.
//! [`Repository::collect`] removes objects nothing names any more
//! (`docs/adr/0029-op-log-horizon-and-gc.md`).

mod batch;
mod collect;
mod lock;
mod object;
mod pack;
mod repack;

pub use batch::{barrier, BatchStats, ObjectBatch};
pub use collect::CollectStats;
pub use lock::{atomic_write, RepoLock};
pub use object::{
    Blob, EntryKind, HashAlg, Object, ObjectError, ObjectId, ObjectKind, Tree, TreeEntry,
};
pub use pack::PackError;
pub use repack::{roll_up_len, ObjectCounts, RepackStats, ROLL_UP_THRESHOLD};

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pack::PackCache;

/// Name of the control directory placed at the root of an omoplata repository.
pub const CONTROL_DIR: &str = ".omoplata";

/// Name of the advisory lock file inside the control directory (ADR-0008).
pub const LOCK_FILE: &str = "lock";

/// Name of the landing-runner lock file inside the control directory
/// (ADR-0020). Held for the runner's whole life so at most one runner drains
/// the landing queue at a time.
pub const RUNNER_LOCK_FILE: &str = "landing-runner.lock";

/// Errors that can occur while operating on an omoplata store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A control directory already exists at the target root.
    #[error("an omoplata repository already exists at {0}")]
    AlreadyInitialized(PathBuf),
    /// No control directory was found at the target root.
    #[error("no omoplata repository found at {0}")]
    NotInitialized(PathBuf),
    /// The requested object is not present in the store.
    #[error("object not found: {0}")]
    ObjectNotFound(ObjectId),
    /// A stored object's bytes do not hash to the id used to look it up.
    #[error("integrity check failed for object {0}")]
    Integrity(ObjectId),
    /// A pack or pack index failed validation (ADR-0024).
    #[error("corrupt pack {path}: {reason}")]
    CorruptPack {
        /// The index or pack file that was refused.
        path: PathBuf,
        /// What check failed.
        reason: PackError,
    },
    /// Another process is repacking the store.
    #[error("another process is repacking this repository")]
    RepackBusy,
    /// An object could not be parsed.
    #[error(transparent)]
    Object(#[from] ObjectError),
    /// A filesystem operation failed.
    #[error("i/o error at {path}: {source}")]
    Io {
        /// Path being operated on when the error occurred.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },
}

fn io(path: impl AsRef<Path>) -> impl FnOnce(std::io::Error) -> StoreError {
    let path = path.as_ref().to_path_buf();
    move |source| StoreError::Io { path, source }
}

/// Upper bound on lookup rounds while the pack directory keeps changing under
/// a reader. Each extra round needs a concurrent publish or retire.
const MAX_LOOKUP_ROUNDS: usize = 16;

/// A handle to an omoplata repository rooted at `root`.
///
/// Clones share one in-memory view of the store's packs.
#[derive(Debug, Clone)]
pub struct Repository {
    root: PathBuf,
    packs: Arc<PackCache>,
}

impl Repository {
    /// The repository root (the directory that contains `.omoplata/`).
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path to the control directory.
    #[must_use]
    pub fn control_dir(&self) -> PathBuf {
        self.root.join(CONTROL_DIR)
    }

    /// Initialize a new omoplata repository at `root`.
    ///
    /// Creates the `.omoplata/` control directory with an `objects/` store,
    /// a `refs/` directory, and a `config` file.
    ///
    /// # Errors
    /// Returns [`StoreError::AlreadyInitialized`] if a control directory is
    /// already present, or [`StoreError::Io`] on any filesystem failure.
    pub fn init(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        let root = root.as_ref().to_path_buf();
        let control = root.join(CONTROL_DIR);
        if control.exists() {
            return Err(StoreError::AlreadyInitialized(root));
        }
        let pack_dir = control.join("objects").join(pack::PACK_DIR);
        fs::create_dir_all(&pack_dir).map_err(io(&pack_dir))?;
        fs::create_dir_all(control.join("refs")).map_err(io(control.join("refs")))?;
        fs::write(control.join("config"), "[core]\nformat_version = 0\n")
            .map_err(io(control.join("config")))?;
        Ok(Self::at(root))
    }

    fn at(root: PathBuf) -> Self {
        Self {
            root,
            packs: Arc::new(PackCache::default()),
        }
    }

    /// Open an existing omoplata repository rooted at `root`.
    ///
    /// # Errors
    /// Returns [`StoreError::NotInitialized`] if no control directory exists.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        let root = root.as_ref().to_path_buf();
        if root.join(CONTROL_DIR).is_dir() {
            Ok(Self::at(root))
        } else {
            Err(StoreError::NotInitialized(root))
        }
    }

    /// Whether an omoplata repository exists at `root`.
    #[must_use]
    pub fn exists(root: impl AsRef<Path>) -> bool {
        root.as_ref().join(CONTROL_DIR).is_dir()
    }

    /// Path to the advisory lock file (`.omoplata/lock`).
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.control_dir().join(LOCK_FILE)
    }

    /// Take an **exclusive**, blocking advisory lock on the repository's mutable
    /// state, returning a guard that releases it on drop (ADR-0008).
    ///
    /// Hold the returned [`RepoLock`] across a whole `load -> mutate -> save`
    /// critical section (ref updates, op-log appends, undo, auto-rebase) so the
    /// read-modify-write cycle is atomic with respect to every other `omo`
    /// process. Blocks until the lock is acquired; the lock is also released
    /// automatically if the process dies while holding it, so there is no stale
    /// lock to clean up. Read-only callers do not need the lock, because
    /// [`atomic_write`] guarantees they never observe a torn file.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the lock file cannot be opened or locked.
    pub fn lock(&self) -> Result<RepoLock, StoreError> {
        RepoLock::acquire(self.lock_path())
    }

    /// Try to take the exclusive advisory lock **without blocking** (ADR-0008).
    ///
    /// Returns `Ok(Some(guard))` if the lock was free and is now held, or
    /// `Ok(None)` if another process currently holds it — letting a caller
    /// report "repository busy" instead of waiting.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the lock file cannot be opened, or locking fails for
    /// a reason other than the lock being held.
    pub fn try_lock(&self) -> Result<Option<RepoLock>, StoreError> {
        RepoLock::try_acquire(self.lock_path())
    }

    /// Try to become the repository's **single landing runner** (ADR-0020,
    /// ADR-0008 Option C) without blocking.
    ///
    /// This is a separate lock from [`lock`](Self::lock): the runner holds it
    /// for its whole life while each landing still takes the repository lock
    /// for its own critical section, so enqueues, reads, and direct `omo land`
    /// calls keep working while a runner is up. Returns `Ok(None)` if another
    /// runner holds it. Like every `flock`, it is released if the runner dies.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the lock file cannot be opened, or locking fails
    /// for a reason other than the lock being held.
    pub fn try_lock_runner(&self) -> Result<Option<RepoLock>, StoreError> {
        RepoLock::try_acquire(self.control_dir().join(RUNNER_LOCK_FILE))
    }

    /// Loose-object path for `id`: `.omoplata/objects/<alg>/<xx>/<rest>`.
    fn object_path(&self, id: &ObjectId) -> PathBuf {
        let hex = id.hex();
        let (shard, rest) = hex.split_at(2);
        self.objects_dir()
            .join(id.alg().as_str())
            .join(shard)
            .join(rest)
    }

    pub(crate) fn objects_dir(&self) -> PathBuf {
        self.control_dir().join("objects")
    }

    /// The pack directory, `.omoplata/objects/pack` (ADR-0024).
    pub(crate) fn pack_dir(&self) -> PathBuf {
        self.objects_dir().join(pack::PACK_DIR)
    }

    /// Write an object into the store as a loose file, returning its content
    /// address.
    ///
    /// Idempotent: an already-present object (loose or packed) is left
    /// untouched. The write is crash-atomic (staged to a temp file, `fsync`ed,
    /// and `rename`d into place, then the directory `fsync`ed — see
    /// [`atomic_write`]) so readers never observe a partial object and a crash
    /// cannot leave a torn one. To write more than one object, use
    /// [`batch`](Self::batch): it costs two files and two barriers in total.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] on any filesystem failure.
    pub fn write_object(&self, object: &Object) -> Result<ObjectId, StoreError> {
        let bytes = object.serialize();
        let id = ObjectId::of_serialized(HashAlg::Sha256, &bytes);
        if self.contains_known(&id)? {
            return Ok(id);
        }
        let path = self.object_path(&id);
        let dir = path
            .parent()
            .map_or_else(|| self.objects_dir(), Path::to_path_buf);
        fs::create_dir_all(&dir).map_err(io(&dir))?;
        atomic_write(&path, &bytes)?;
        Ok(id)
    }

    /// Start an [`ObjectBatch`]: many object writes published as one pack
    /// behind one durability barrier (ADR-0012, ADR-0024).
    ///
    /// Use this instead of [`write_object`](Self::write_object) when writing
    /// more than one object at once, such as a snapshot or a git import.
    /// Objects become visible only when [`ObjectBatch::commit`] returns.
    #[must_use]
    pub fn batch(&self) -> ObjectBatch<'_> {
        ObjectBatch::new(self)
    }

    /// Whether `id` is in a pack this handle already knows or is a loose file.
    /// Never rescans the pack directory, so a `false` may be stale; callers use
    /// it only to skip redundant writes, where a stale `false` costs a
    /// duplicate write and nothing else.
    ///
    /// A hit on a loose file refreshes its modification time, so an object a
    /// writer is about to name again starts a new grace period before
    /// [`collect`](Self::collect) may remove it (ADR-0029).
    ///
    /// A hit in a cached pack counts only while that pack's index is still
    /// published: another handle's [`collect`](Self::collect) may have retired
    /// it without keeping `id`, so a retired hit rescans and asks again rather
    /// than skip a write the store now needs.
    pub(crate) fn contains_known(&self, id: &ObjectId) -> Result<bool, StoreError> {
        let dir = self.pack_dir();
        for attempt in 0..2 {
            let packs = self.packs.packs(&dir)?;
            match packs.iter().find(|p| p.index.find(id).is_some()) {
                Some(p) if dir.join(format!("{}.idx", p.stem)).exists() => return Ok(true),
                Some(_) if attempt == 0 => {
                    self.packs.rescan(&dir, true)?;
                }
                _ => break,
            }
        }
        let path = self.object_path(id);
        if !path.exists() {
            return Ok(false);
        }
        // Best-effort: a read-only store still dedupes, it just cannot refresh.
        if let Ok(f) = fs::File::options().write(true).open(&path) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
        // A collection may have set the file aside before the refresh landed;
        // then it is not ours to rely on, so write it again (ADR-0029).
        Ok(path.exists())
    }

    /// Look `id` up the way every read does (K5): packs this handle knows,
    /// then the loose file, then a rescan and the same again. A miss is final
    /// only after a round that **began** from a scan made during this lookup
    /// and whose closing rescan saw no change, so an object a concurrent repack
    /// or unpack moved between a pack and a loose file is still found. (The
    /// first round starts from the cache, which may predate a publish, so it
    /// can never end a lookup with a miss.) `from_pack` and
    /// `from_loose` turn a hit into the caller's result.
    fn lookup<T>(
        &self,
        id: &ObjectId,
        mut from_pack: impl FnMut(&pack::Pack) -> Option<Result<T, StoreError>>,
        mut from_loose: impl FnMut(&Path) -> Result<Option<T>, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        let dir = self.pack_dir();
        let path = self.object_path(id);
        let mut fresh = false;
        for _ in 0..MAX_LOOKUP_ROUNDS {
            for p in self.packs.packs(&dir)? {
                if let Some(hit) = from_pack(&p) {
                    return hit.map(Some);
                }
            }
            if let Some(hit) = from_loose(&path)? {
                return Ok(Some(hit));
            }
            let changed = self.packs.rescan(&dir, false)?;
            if fresh && !changed {
                return Ok(None);
            }
            fresh = true;
        }
        Ok(None)
    }

    /// The raw envelope bytes of `id`, if stored.
    fn read_raw(&self, id: &ObjectId) -> Result<Option<Vec<u8>>, StoreError> {
        self.lookup(
            id,
            |p| p.read(id),
            |path| match fs::read(path) {
                Ok(b) => Ok(Some(b)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(StoreError::Io {
                    path: path.to_path_buf(),
                    source,
                }),
            },
        )
    }

    /// Read and verify an object by its content address.
    ///
    /// # Errors
    /// Returns [`StoreError::ObjectNotFound`] if absent, [`StoreError::Integrity`]
    /// if the stored bytes do not hash to `id`, [`StoreError::Object`] if the
    /// bytes are malformed, [`StoreError::CorruptPack`] if a pack index is
    /// invalid, or [`StoreError::Io`] on filesystem failure.
    pub fn read_object(&self, id: &ObjectId) -> Result<Object, StoreError> {
        let bytes = self
            .read_raw(id)?
            .ok_or_else(|| StoreError::ObjectNotFound(id.clone()))?;
        if ObjectId::of_serialized(id.alg(), &bytes) != *id {
            return Err(StoreError::Integrity(id.clone()));
        }
        Ok(Object::deserialize(&bytes)?)
    }

    /// Whether an object with `id` is present (packed or loose).
    ///
    /// A pack index that fails validation reads as absent here; use
    /// [`read_object`](Self::read_object) or [`object_counts`](Self::object_counts)
    /// to surface the error.
    #[must_use]
    pub fn has_object(&self, id: &ObjectId) -> bool {
        self.lookup(
            id,
            |p| p.index.find(id).map(|_| Ok(())),
            |path| Ok(path.exists().then_some(())),
        )
        .is_ok_and(|hit| hit.is_some())
    }

    /// Register a pack this process just published.
    pub(crate) fn adopt_pack(&self, idx: &Path) -> Result<(), StoreError> {
        if let Some(p) = pack::Pack::open(idx)? {
            self.packs.add(p);
        }
        Ok(())
    }

    /// Convenience: store raw bytes as a blob and return its id.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] on any filesystem failure.
    pub fn write_blob(&self, bytes: impl Into<Vec<u8>>) -> Result<ObjectId, StoreError> {
        self.write_object(&Object::Blob(Blob::new(bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn init_creates_control_dir() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        assert!(repo.control_dir().is_dir());
        assert!(repo.control_dir().join("objects").is_dir());
        assert!(repo.control_dir().join("refs").is_dir());
        assert!(repo.control_dir().join("config").is_file());
        assert!(Repository::exists(dir.path()));
    }

    #[test]
    fn init_twice_errors() {
        let dir = tempdir().unwrap();
        Repository::init(dir.path()).unwrap();
        let err = Repository::init(dir.path()).unwrap_err();
        assert!(matches!(err, StoreError::AlreadyInitialized(_)));
    }

    #[test]
    fn open_missing_errors() {
        let dir = tempdir().unwrap();
        let err = Repository::open(dir.path()).unwrap_err();
        assert!(matches!(err, StoreError::NotInitialized(_)));
    }

    #[test]
    fn blob_write_read_roundtrip() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let id = repo.write_blob(b"hello omoplata".to_vec()).unwrap();
        assert!(repo.has_object(&id));
        match repo.read_object(&id).unwrap() {
            Object::Blob(b) => assert_eq!(b.bytes(), b"hello omoplata"),
            other => panic!("expected blob, got {other:?}"),
        }
    }

    #[test]
    fn write_object_is_idempotent() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let a = repo.write_blob(b"x".to_vec()).unwrap();
        let b = repo.write_blob(b"x".to_vec()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn read_missing_object_errors() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let id = Object::Blob(Blob::new(b"nope".to_vec())).id();
        assert!(matches!(
            repo.read_object(&id),
            Err(StoreError::ObjectNotFound(_))
        ));
        assert!(!repo.has_object(&id));
    }

    #[test]
    fn tampered_object_fails_integrity() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let id = repo.write_blob(b"hello".to_vec()).unwrap();
        let hex = id.hex();
        let (shard, rest) = hex.split_at(2);
        let path = repo
            .control_dir()
            .join("objects")
            .join(id.alg().as_str())
            .join(shard)
            .join(rest);
        fs::write(&path, b"blob 5\0HELLO").unwrap();
        // A fresh handle, so nothing is cached.
        let repo = Repository::open(dir.path()).unwrap();
        assert!(matches!(
            repo.read_object(&id),
            Err(StoreError::Integrity(_))
        ));
    }

    #[test]
    fn tree_write_read_roundtrip() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let blob_id = repo.write_blob(b"fn main() {}".to_vec()).unwrap();
        let mut tree = Tree::new();
        tree.insert("main.rs", EntryKind::Blob, blob_id.clone())
            .unwrap();
        let tree_id = repo.write_object(&Object::Tree(tree)).unwrap();
        match repo.read_object(&tree_id).unwrap() {
            Object::Tree(t) => {
                let e = t.get("main.rs").unwrap();
                assert_eq!(e.id, blob_id);
                assert_eq!(e.kind, EntryKind::Blob);
            }
            other => panic!("expected tree, got {other:?}"),
        }
    }
}
