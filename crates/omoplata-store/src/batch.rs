//! Batched object writes with one durability barrier per batch (ADR-0012),
//! published as one pack (ADR-0024).
//!
//! [`Repository::write_object`] is crash-atomic and durable *per object*: it
//! stages to a temp file, `fsync`s it, `rename`s it into place, and `fsync`s the
//! shard directory. That is two full flushes and a file create per object. On
//! macOS, Rust's `sync_all` is `fcntl(F_FULLFSYNC)`, which flushes the drive's
//! write cache and costs roughly 20 ms on Apple SSDs. Importing 8,436 git
//! objects through that path spent about 340 s waiting on flushes (issue #31).
//!
//! An [`ObjectBatch`] streams every new object into **one pack file**
//! (`crate::pack`), so a batch costs two files and two barriers whatever its
//! size:
//!
//! 1. [`ObjectBatch::write`] appends each new object to a temporary pack.
//!    **Nothing is published yet**: no index names the pack, so no reader or
//!    later writer can see a partial object.
//! 2. [`ObjectBatch::commit`] closes the pack, writes its index to a temp file,
//!    runs **one durability barrier** over both, renames the index into place
//!    (which publishes every object at once), then runs a second barrier so the
//!    rename itself is durable.
//!
//! The invariant the per-object path guarantees still holds: **an object that
//! is visible at its content address is complete and durable** (B1, K3). A
//! crash before the index rename leaves only an unindexed pack and temp files,
//! which nothing reads. The models are machine-checked in
//! `verus/omoplata_git_bridge_model.rs` (B1) and `verus/omoplata_pack_model.rs`
//! (K1-K6).
//!
//! Dropping an uncommitted batch removes its temp files and publishes nothing.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::lock::temp_sibling;
use crate::object::{HashAlg, Object, ObjectId};
use crate::pack::{self, PackWriter};
use crate::{io, Repository, StoreError};

/// What a committed batch did. Returned by [`ObjectBatch::commit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchStats {
    /// Objects newly published by this batch (already-present objects and
    /// duplicates within the batch are not counted).
    pub published: usize,
    /// Durability barriers run. At most two per batch, however many objects it
    /// published: this is the property that fixes issue #31.
    pub barriers: usize,
}

/// A set of object writes that become visible and durable together.
///
/// Create one with [`Repository::batch`], stage objects with
/// [`write`](Self::write), and publish them with [`commit`](Self::commit).
#[derive(Debug)]
pub struct ObjectBatch<'r> {
    repo: &'r Repository,
    /// The pack being written; created on the first new object.
    writer: Option<PackWriter>,
}

impl<'r> ObjectBatch<'r> {
    pub(crate) const fn new(repo: &'r Repository) -> Self {
        Self { repo, writer: None }
    }

    /// Stage `object` and return its content address.
    ///
    /// Idempotent: an object already present in the store, or already staged in
    /// this batch, is not written again. A staged object is **not** visible
    /// through [`Repository::has_object`] or [`Repository::read_object`] until
    /// [`commit`](Self::commit) returns.
    ///
    /// # Errors
    /// [`StoreError::Io`] if the pack cannot be written.
    pub fn write(&mut self, object: &Object) -> Result<ObjectId, StoreError> {
        let bytes = object.serialize();
        let id = ObjectId::of_serialized(HashAlg::Sha256, &bytes);
        if self.writer.as_ref().is_some_and(|w| w.contains(&id)) {
            return Ok(id);
        }
        if self.repo.contains_known(&id)? {
            return Ok(id);
        }
        let writer = match &mut self.writer {
            Some(w) => w,
            slot @ None => slot.insert(PackWriter::new(&self.repo.pack_dir(), HashAlg::Sha256)?),
        };
        writer.add(&id, &bytes)?;
        Ok(id)
    }

    /// Whether `id` is staged in this batch or already in the store.
    ///
    /// # Errors
    /// [`StoreError::CorruptPack`] or [`StoreError::Io`] if the store's packs
    /// cannot be read.
    pub fn contains(&self, id: &ObjectId) -> Result<bool, StoreError> {
        if self.writer.as_ref().is_some_and(|w| w.contains(id)) {
            return Ok(true);
        }
        self.repo.contains_known(id)
    }

    /// How many objects are staged and waiting for [`commit`](Self::commit).
    #[must_use]
    pub fn len(&self) -> usize {
        self.writer.as_ref().map_or(0, PackWriter::len)
    }

    /// Whether nothing is staged.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Make every staged object durable, then publish them all at once.
    ///
    /// Runs at most two durability barriers regardless of how many objects were
    /// staged: one over the pack and its index before the index is renamed into
    /// place, one over the pack directory after.
    ///
    /// # Errors
    /// [`StoreError::Io`] if writing, a barrier, or the publishing rename fails.
    /// Nothing is published unless the index rename succeeded.
    pub fn commit(mut self) -> Result<BatchStats, StoreError> {
        let Some(writer) = self.writer.take() else {
            return Ok(BatchStats::default());
        };
        if writer.len() == 0 {
            return Ok(BatchStats::default());
        }
        let done = writer.finish()?;
        let barriers = match pack::publish(&done) {
            Ok(n) => n,
            Err(e) => {
                pack::discard(&done);
                return Err(e);
            }
        };
        self.repo.adopt_pack(&done.idx)?;
        self.repo.maybe_roll_up();
        Ok(BatchStats {
            published: done.count,
            barriers,
        })
    }
}

/// Write `objects` as loose files with two barriers in total: stage every temp
/// file, one barrier, rename each into place, one barrier over the shard
/// directories. Used by [`Repository::unpack`]. `objects` is consumed one at a
/// time, so only staging paths are held in memory, never object bytes.
pub(crate) fn write_loose_batch(
    repo: &Repository,
    objects: impl IntoIterator<Item = Result<(ObjectId, Vec<u8>), StoreError>>,
) -> Result<usize, StoreError> {
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut dirs = std::collections::BTreeSet::new();
    let mut seen = HashSet::new();
    let cleanup = |staged: &[(PathBuf, PathBuf)]| {
        for (tmp, _) in staged {
            let _ = fs::remove_file(tmp);
        }
    };
    for next in objects {
        let (id, bytes) = match next {
            Ok(x) => x,
            Err(e) => {
                cleanup(&staged);
                return Err(e);
            }
        };
        let path = repo.object_path(&id);
        if !seen.insert(id) || path.exists() {
            continue;
        }
        let dir = path
            .parent()
            .map_or_else(|| repo.control_dir(), Path::to_path_buf);
        let staged_one = (|| {
            fs::create_dir_all(&dir).map_err(io(&dir))?;
            let tmp = temp_sibling(&path);
            let mut file = File::create(&tmp).map_err(io(&tmp))?;
            file.write_all(&bytes).map_err(io(&tmp))?;
            Ok::<_, StoreError>(tmp)
        })();
        match staged_one {
            Ok(tmp) => staged.push((tmp, path)),
            Err(e) => {
                cleanup(&staged);
                return Err(e);
            }
        }
        // The shard and every ancestor up to `objects/` may be new: sync them
        // all, so the new entries survive a crash before packs are retired.
        let mut d = Some(dir.as_path());
        while let Some(p) = d {
            dirs.insert(p.to_path_buf());
            if p == repo.objects_dir() {
                break;
            }
            d = p.parent();
        }
    }
    if staged.is_empty() {
        return Ok(0);
    }
    let files: Vec<&Path> = staged.iter().map(|(tmp, _)| tmp.as_path()).collect();
    if let Err(e) = barrier(&files) {
        cleanup(&staged);
        return Err(e);
    }
    for (i, (tmp, path)) in staged.iter().enumerate() {
        if let Err(source) = fs::rename(tmp, path) {
            cleanup(&staged[i..]);
            return Err(StoreError::Io {
                path: path.clone(),
                source,
            });
        }
    }
    let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    barrier(&dirs)?;
    Ok(staged.len())
}

/// One durability barrier over `paths` (files or directories on one volume).
///
/// When this returns, the data of every path (and, for a directory, its
/// entries) has reached stable storage. The cost is what fixes issue #31: one
/// drive-cache flush for the whole set instead of one per path.
///
/// - **Linux / Android**: one `syncfs(2)` on the volume holding `paths`.
/// - **macOS / iOS**: a plain `fsync(2)` per path hands its data to the drive
///   (on Darwin a plain `fsync` does not flush the drive cache, so it is cheap),
///   then one `fcntl(F_FULLFSYNC)` flushes the drive cache once.
/// - **Elsewhere** (Windows, …): `sync_all` per file. Correct, and no faster
///   than the per-object path; directories are skipped where they cannot be
///   opened, as in [`crate::atomic_write`].
///
/// # Errors
/// [`StoreError::Io`] if a path cannot be opened or synced.
pub fn barrier(paths: &[&Path]) -> Result<(), StoreError> {
    let Some(first) = paths.first() else {
        return Ok(());
    };
    platform_barrier(first, paths)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn platform_barrier(first: &Path, _paths: &[&Path]) -> Result<(), StoreError> {
    let file = File::open(first).map_err(io(first))?;
    rustix::fs::syncfs(&file).map_err(|e| StoreError::Io {
        path: first.to_path_buf(),
        source: e.into(),
    })
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn platform_barrier(first: &Path, paths: &[&Path]) -> Result<(), StoreError> {
    for path in paths {
        let file = File::open(path).map_err(io(path))?;
        rustix::fs::fsync(&file).map_err(|e| StoreError::Io {
            path: path.to_path_buf(),
            source: e.into(),
        })?;
    }
    let file = File::open(first).map_err(io(first))?;
    rustix::fs::fcntl_fullfsync(&file).map_err(|e| StoreError::Io {
        path: first.to_path_buf(),
        source: e.into(),
    })
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
fn platform_barrier(_first: &Path, paths: &[&Path]) -> Result<(), StoreError> {
    for path in paths {
        if path.is_dir() {
            if let Ok(dir) = File::open(path) {
                let _ = dir.sync_all();
            }
            continue;
        }
        let file = File::open(path).map_err(io(path))?;
        file.sync_all().map_err(io(path))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::Blob;
    use tempfile::tempdir;

    fn blob(bytes: &[u8]) -> Object {
        Object::Blob(Blob::new(bytes.to_vec()))
    }

    fn stray_temp_files(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if entry.file_name().to_string_lossy().contains(".tmp.") {
                    out.push(path);
                }
            }
        }
        out
    }

    #[test]
    fn committed_objects_are_readable() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let mut batch = repo.batch();
        let a = batch.write(&blob(b"alpha")).unwrap();
        let b = batch.write(&blob(b"beta")).unwrap();
        let stats = batch.commit().unwrap();
        assert_eq!(stats.published, 2);
        assert!(matches!(repo.read_object(&a).unwrap(), Object::Blob(x) if x.bytes() == b"alpha"));
        assert!(matches!(repo.read_object(&b).unwrap(), Object::Blob(x) if x.bytes() == b"beta"));
        assert!(stray_temp_files(&repo.control_dir()).is_empty());
    }

    #[test]
    fn staged_objects_are_invisible_until_commit() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let mut batch = repo.batch();
        let id = batch.write(&blob(b"not yet")).unwrap();
        assert!(!repo.has_object(&id), "a staged object must not be visible");
        batch.commit().unwrap();
        assert!(repo.has_object(&id));
    }

    #[test]
    fn dropped_batch_publishes_nothing_and_cleans_up() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let id = {
            let mut batch = repo.batch();
            batch.write(&blob(b"abandoned")).unwrap()
        };
        assert!(!repo.has_object(&id));
        assert!(stray_temp_files(&repo.control_dir()).is_empty());
    }

    #[test]
    fn duplicates_and_present_objects_are_not_restaged() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let present = repo.write_blob(b"already here".to_vec()).unwrap();
        let mut batch = repo.batch();
        assert_eq!(batch.write(&blob(b"already here")).unwrap(), present);
        batch.write(&blob(b"twice")).unwrap();
        batch.write(&blob(b"twice")).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.commit().unwrap().published, 1);
    }

    /// Regression for issue #31: the number of durability barriers does not
    /// grow with the number of objects.
    #[test]
    fn barrier_count_is_independent_of_object_count() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let mut batch = repo.batch();
        for i in 0..500u32 {
            batch.write(&blob(&i.to_le_bytes())).unwrap();
        }
        let stats = batch.commit().unwrap();
        assert_eq!(stats.published, 500);
        assert_eq!(stats.barriers, 2);
    }

    #[test]
    fn empty_batch_runs_no_barrier() {
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let stats = repo.batch().commit().unwrap();
        assert_eq!(stats, BatchStats::default());
    }

    #[test]
    fn barrier_accepts_files_and_directories() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, b"x").unwrap();
        barrier(&[file.as_path(), dir.path()]).unwrap();
        barrier(&[]).unwrap();
    }
}
