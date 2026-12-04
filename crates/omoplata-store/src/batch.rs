//! Batched object writes with one durability barrier per batch (ADR-0011).
//!
//! [`Repository::write_object`] is crash-atomic and durable *per object*: it
//! stages to a temp file, `fsync`s it, `rename`s it into place, and `fsync`s the
//! shard directory. That is two full flushes per object. On macOS, Rust's
//! `sync_all` is `fcntl(F_FULLFSYNC)`, which flushes the drive's write cache and
//! costs roughly 20 ms on Apple SSDs. Importing 8,436 git objects through that
//! path spent about 340 s waiting on flushes and about 16 s computing (issue
//! #31).
//!
//! An [`ObjectBatch`] writes the same bytes to the same places, but moves the
//! flushes to the end of the batch:
//!
//! 1. [`ObjectBatch::write`] stages each new object to a temp sibling of its
//!    final path. **Nothing is published yet**: the object is not visible under
//!    its content address, so no reader or later writer can see a partial one.
//! 2. [`ObjectBatch::commit`] runs **one durability barrier** over every staged
//!    file ([`barrier`]), then renames each temp file to its final name, then
//!    runs a second barrier so the renames themselves are durable.
//!
//! The invariant the per-object path guarantees still holds: **an object that
//! is visible at its content address is complete and durable.** A crash before
//! the first barrier leaves only temp files (which nothing reads). A crash
//! between the barriers leaves some renames unpublished, and the next write of
//! that object simply stages it again. The model of this state machine is
//! machine-checked in `verus/omoplata_git_bridge_model.rs`.
//!
//! Dropping an uncommitted batch removes its temp files and publishes nothing.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::lock::temp_sibling;
use crate::object::{Object, ObjectId};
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
    /// `(temp path, final path)` for every object staged and not yet published.
    staged: Vec<(PathBuf, PathBuf)>,
    /// Ids staged in this batch, so a repeated write is a no-op.
    pending: HashSet<ObjectId>,
    /// Shard directories that will receive a rename, synced by the second
    /// barrier.
    dirs: BTreeSet<PathBuf>,
}

impl<'r> ObjectBatch<'r> {
    pub(crate) fn new(repo: &'r Repository) -> Self {
        Self {
            repo,
            staged: Vec::new(),
            pending: HashSet::new(),
            dirs: BTreeSet::new(),
        }
    }

    /// Stage `object` and return its content address.
    ///
    /// Idempotent: an object already present in the store, or already staged in
    /// this batch, is not written again. A staged object is **not** visible
    /// through [`Repository::has_object`] or [`Repository::read_object`] until
    /// [`commit`](Self::commit) returns.
    ///
    /// # Errors
    /// [`StoreError::Io`] if the shard directory or temp file cannot be written.
    pub fn write(&mut self, object: &Object) -> Result<ObjectId, StoreError> {
        let id = object.id();
        if self.pending.contains(&id) {
            return Ok(id);
        }
        let path = self.repo.object_path(&id);
        if path.exists() {
            return Ok(id);
        }
        let dir = path
            .parent()
            .map_or_else(|| self.repo.control_dir(), Path::to_path_buf);
        fs::create_dir_all(&dir).map_err(io(&dir))?;
        let tmp = temp_sibling(&path);
        let mut file = File::create(&tmp).map_err(io(&tmp))?;
        file.write_all(&object.serialize()).map_err(io(&tmp))?;
        drop(file);
        self.staged.push((tmp, path));
        self.pending.insert(id.clone());
        self.dirs.insert(dir);
        Ok(id)
    }

    /// How many objects are staged and waiting for [`commit`](Self::commit).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.staged.len()
    }

    /// Whether nothing is staged.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.staged.is_empty()
    }

    /// Make every staged object durable, then publish it at its content address.
    ///
    /// Runs at most two durability barriers regardless of how many objects were
    /// staged: one over the staged file contents before any rename, one over the
    /// shard directories after the renames.
    ///
    /// # Errors
    /// [`StoreError::Io`] if a barrier or a rename fails. Objects renamed before
    /// the failure are complete (the first barrier already covered their data);
    /// the rest stay unpublished and their temp files are removed.
    pub fn commit(mut self) -> Result<BatchStats, StoreError> {
        let staged = std::mem::take(&mut self.staged);
        let dirs = std::mem::take(&mut self.dirs);
        if staged.is_empty() {
            return Ok(BatchStats::default());
        }
        let files: Vec<&Path> = staged.iter().map(|(tmp, _)| tmp.as_path()).collect();
        barrier(&files)?;
        let mut published = 0usize;
        let mut rest = staged.iter();
        for (tmp, path) in rest.by_ref() {
            if let Err(source) = fs::rename(tmp, path) {
                // Clean up the temp files that will now never be published.
                let _ = fs::remove_file(tmp);
                for (left, _) in rest {
                    let _ = fs::remove_file(left);
                }
                return Err(StoreError::Io {
                    path: path.clone(),
                    source,
                });
            }
            published += 1;
        }
        let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
        barrier(&dirs)?;
        Ok(BatchStats {
            published,
            barriers: 2,
        })
    }
}

impl Drop for ObjectBatch<'_> {
    fn drop(&mut self) {
        // An uncommitted batch publishes nothing: remove its temp files.
        for (tmp, _) in &self.staged {
            let _ = fs::remove_file(tmp);
        }
    }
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
