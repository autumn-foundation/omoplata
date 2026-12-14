//! Folding loose objects and small packs into one pack, and the reverse
//! (ADR-0024).
//!
//! Every repack follows one order, the one `verus/omoplata_pack_model.rs`
//! proves keeps every visible object visible (K4):
//!
//! 1. copy each source object into a new pack, verifying its digest;
//! 2. publish the new pack (barrier, index rename, barrier);
//! 3. only then retire the sources: a pack's index before its data, and loose
//!    files one by one.
//!
//! A reader that misses in its cached packs checks the loose file and then
//! rescans the pack directory (K5), so an object moved mid-read is still found.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::batch::write_loose_batch;
use crate::lock::RepoLock;
use crate::object::{HashAlg, ObjectId};
use crate::pack::{self, Pack, PackWriter, BATCH_LEVEL, REPACK_LEVEL};
use crate::{io, Repository, StoreError};
use flate2::Compression;

/// Above this many packs, a committed batch rolls up its smallest packs.
pub const ROLL_UP_THRESHOLD: usize = 8;

/// Leftover temp files and unindexed packs older than this are removed by a
/// full repack. Younger ones may belong to a writer that is still running.
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

/// Name of the lock that serializes repacks, inside the pack directory.
const REPACK_LOCK: &str = "repack.lock";

/// How objects are stored right now. Returned by [`Repository::object_counts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ObjectCounts {
    /// Objects stored as loose files.
    pub loose: usize,
    /// Published packs.
    pub packs: usize,
    /// Entries across all packs (an object in two packs counts twice).
    pub packed: usize,
    /// Bytes those entries take in their packs (deflated where that was
    /// smaller, ADR-0027).
    pub packed_bytes: u64,
    /// Bytes those entries decode to: their envelopes' total length.
    pub packed_raw_bytes: u64,
}

/// What a repack did. Returned by [`Repository::repack`] and
/// [`Repository::unpack`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepackStats {
    /// Objects written: into the new pack, or as loose files for an unpack.
    pub written: usize,
    /// Packs retired.
    pub packs_removed: usize,
    /// Loose files removed.
    pub loose_removed: usize,
    /// File stem of the new pack (`pack-<hex>`), if one was written.
    pub pack: Option<String>,
}

impl Repository {
    /// Every loose object file: `(id, path)`. Temp files are skipped.
    pub(crate) fn loose_objects(&self) -> Result<Vec<(ObjectId, PathBuf)>, StoreError> {
        let mut out = Vec::new();
        let alg = HashAlg::Sha256;
        let root = self.objects_dir().join(alg.as_str());
        let shards = match fs::read_dir(&root) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(source) => return Err(StoreError::Io { path: root, source }),
        };
        for shard in shards.flatten() {
            let shard_name = shard.file_name().to_string_lossy().into_owned();
            if shard_name.len() != 2 || !shard.path().is_dir() {
                continue;
            }
            let entries = fs::read_dir(shard.path()).map_err(io(shard.path()))?;
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                if let Ok(id) = format!("{alg}:{shard_name}{name}").parse::<ObjectId>() {
                    out.push((id, entry.path()));
                }
            }
        }
        out.sort_by(|a, b| a.0.digest().cmp(b.0.digest()));
        Ok(out)
    }

    /// How many loose objects, packs, and packed entries the store holds.
    ///
    /// # Errors
    /// [`StoreError::CorruptPack`] if a pack index is invalid, or
    /// [`StoreError::Io`] if a directory cannot be read.
    pub fn object_counts(&self) -> Result<ObjectCounts, StoreError> {
        let dir = self.pack_dir();
        self.packs.rescan(&dir, true)?;
        let packs = self.packs.packs(&dir)?;
        Ok(ObjectCounts {
            loose: self.loose_objects()?.len(),
            packs: packs.len(),
            packed: packs.iter().map(|p| p.index.len()).sum(),
            packed_bytes: packs.iter().map(|p| p.index.sizes().0).sum(),
            packed_raw_bytes: packs.iter().map(|p| p.index.sizes().1).sum(),
        })
    }

    pub(crate) fn repack_lock(&self, wait: bool) -> Result<Option<RepoLock>, StoreError> {
        let dir = self.pack_dir();
        fs::create_dir_all(&dir).map_err(io(&dir))?;
        let path = dir.join(REPACK_LOCK);
        if wait {
            RepoLock::acquire(path).map(Some)
        } else {
            RepoLock::try_acquire(path)
        }
    }

    /// Fold every loose object and every pack into **one** pack, then remove
    /// the loose files and old packs. This is also the migration for a
    /// repository written before packs existed, and for packs written before
    /// compression (ADR-0027): a lone version-1 pack is rewritten too. Blocks
    /// while another repack runs.
    ///
    /// Safe to run while other `omo` commands read and write: objects are
    /// removed from their old place only after the new pack holding them is
    /// durable and published.
    ///
    /// # Errors
    /// [`StoreError::Integrity`] if a source object's bytes do not match its
    /// id (nothing is removed then), [`StoreError::CorruptPack`] for an invalid
    /// index, or [`StoreError::Io`].
    pub fn repack(&self) -> Result<RepackStats, StoreError> {
        let _lock = self.repack_lock(true)?;
        let dir = self.pack_dir();
        self.packs.rescan(&dir, true)?;
        let packs = self.packs.packs(&dir)?;
        let loose = self.loose_objects()?;
        let current = packs.iter().all(|p| p.index.is_current());
        let stats = if packs.len() <= 1 && loose.is_empty() && current {
            RepackStats::default()
        } else {
            self.fold(&packs, &loose, REPACK_LEVEL, &|_| true)?
        };
        self.remove_stale_leftovers();
        Ok(stats)
    }

    /// Roll up the smallest packs when there are more than
    /// [`ROLL_UP_THRESHOLD`] of them, so pack counts stay logarithmic in the
    /// number of batches. Best-effort: skipped if another repack is running,
    /// and a failure leaves only extra packs behind, which reads tolerate.
    pub(crate) fn maybe_roll_up(&self) {
        let _ = self.roll_up();
    }

    fn roll_up(&self) -> Result<Option<RepackStats>, StoreError> {
        let dir = self.pack_dir();
        if self.packs.packs(&dir)?.len() <= ROLL_UP_THRESHOLD {
            return Ok(None);
        }
        let Some(_lock) = self.repack_lock(false)? else {
            return Ok(None);
        };
        self.packs.rescan(&dir, true)?;
        let mut packs = self.packs.packs(&dir)?;
        if packs.len() <= ROLL_UP_THRESHOLD {
            return Ok(None);
        }
        packs.sort_by_key(|p| p.index.len());
        let sizes: Vec<usize> = packs.iter().map(|p| p.index.len()).collect();
        let take = roll_up_len(&sizes);
        if take < 2 {
            return Ok(None);
        }
        self.fold(&packs[..take], &[], BATCH_LEVEL, &|_| true)
            .map(Some)
    }

    /// Copy `packs` and `loose` into one new pack, deflating at `level`,
    /// publish it, then retire the sources (K4).
    pub(crate) fn fold(
        &self,
        packs: &[Arc<Pack>],
        loose: &[(ObjectId, PathBuf)],
        level: Compression,
        keep: &dyn Fn(&ObjectId) -> bool,
    ) -> Result<RepackStats, StoreError> {
        let dir = self.pack_dir();
        let mut writer = PackWriter::new(&dir, HashAlg::Sha256)?.with_level(level);
        for p in packs {
            for i in 0..p.index.len() {
                let id = p.index.id(i);
                if writer.contains(&id) || !keep(&id) {
                    continue;
                }
                let bytes = p.read_span(p.index.entry_range(i))?;
                if ObjectId::of_serialized(id.alg(), &bytes) != id {
                    return Err(StoreError::Integrity(id));
                }
                writer.add(&id, &bytes)?;
            }
        }
        for (id, path) in loose {
            if writer.contains(id) || !keep(id) {
                continue;
            }
            let bytes = match fs::read(path) {
                Ok(b) => b,
                // Removed by a concurrent repack that already packed it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(StoreError::Io {
                        path: path.clone(),
                        source,
                    })
                }
            };
            if ObjectId::of_serialized(id.alg(), &bytes) != *id {
                return Err(StoreError::Integrity(id.clone()));
            }
            writer.add(id, &bytes)?;
        }
        let written = writer.len();
        // A collection that keeps nothing from its sources writes no pack:
        // dropping the unfinished writer removes its temp file.
        let new_stem = if written == 0 {
            drop(writer);
            None
        } else {
            let done = writer.finish()?;
            if let Err(e) = pack::publish(&done) {
                pack::discard(&done);
                return Err(e);
            }
            let stem = done
                .idx
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            // A migrated pack can keep its name with a new index; drop the
            // cached handle so the new index is the one this handle sees.
            self.packs.remove(std::slice::from_ref(&stem));
            self.adopt_pack(&done.idx)?;
            Some(stem)
        };

        // Step 3: the new pack is durable and visible; retire the sources.
        let retired: Vec<String> = packs
            .iter()
            .map(|p| p.stem.clone())
            .filter(|s| Some(s) != new_stem.as_ref())
            .collect();
        self.packs.remove(&retired);
        for stem in &retired {
            pack::retire(&dir, stem);
        }
        let mut loose_removed = 0;
        for (_, path) in loose {
            // Shard directories stay, even when empty: a concurrent
            // `write_object` may have just created one and be about to write
            // into it, and writers do not take the repack lock.
            if fs::remove_file(path).is_ok() {
                loose_removed += 1;
            }
        }
        Ok(RepackStats {
            written,
            packs_removed: retired.len(),
            loose_removed,
            pack: new_stem,
        })
    }

    /// Write every packed object back out as a loose file and remove the
    /// packs: the downgrade path to an `omo` that predates packs (ADR-0024).
    ///
    /// # Errors
    /// [`StoreError::Integrity`] if a packed object's bytes do not match its
    /// id (no pack is removed then), [`StoreError::CorruptPack`], or
    /// [`StoreError::Io`].
    pub fn unpack(&self) -> Result<RepackStats, StoreError> {
        let _lock = self.repack_lock(true)?;
        let dir = self.pack_dir();
        self.packs.rescan(&dir, true)?;
        let packs = self.packs.packs(&dir)?;
        // Streamed: each object is read, verified and staged before the next
        // is read, so memory does not grow with the repository.
        let objects = packs.iter().flat_map(|p| {
            (0..p.index.len()).map(move |i| {
                let id = p.index.id(i);
                let bytes = p.read_span(p.index.entry_range(i))?;
                if ObjectId::of_serialized(id.alg(), &bytes) != id {
                    return Err(StoreError::Integrity(id));
                }
                Ok((id, bytes))
            })
        });
        let written = write_loose_batch(self, objects)?;
        let stems: Vec<String> = packs.iter().map(|p| p.stem.clone()).collect();
        self.packs.remove(&stems);
        for stem in &stems {
            pack::retire(&dir, stem);
        }
        Ok(RepackStats {
            written,
            packs_removed: stems.len(),
            loose_removed: 0,
            pack: None,
        })
    }

    /// Remove temp files and unindexed packs that a crashed writer left in the
    /// pack directory, if they are older than [`STALE_AFTER`].
    pub(crate) fn remove_stale_leftovers(&self) {
        let dir = self.pack_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let leftover = name.contains(".tmp.")
                || (name.starts_with("pack-")
                    && Path::new(&name).extension().is_some_and(|e| e == "pack")
                    && !path.with_extension("idx").exists());
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > STALE_AFTER);
            if leftover && old {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

/// How many of the smallest packs to roll up, given pack sizes sorted
/// ascending.
///
/// The answer is the longest prefix whose last pack is smaller than twice the
/// sum of the packs before it. What stays then grows at least geometrically,
/// so the pack count stays logarithmic in the number of objects.
#[must_use]
pub fn roll_up_len(sizes: &[usize]) -> usize {
    let mut prefix = 0usize;
    let mut take = 0usize;
    for (j, &s) in sizes.iter().enumerate() {
        if j > 0 && s < prefix.saturating_mul(2) {
            take = j + 1;
        }
        prefix = prefix.saturating_add(s.max(1));
    }
    take
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roll_up_len_takes_the_non_geometric_prefix() {
        assert_eq!(roll_up_len(&[]), 0);
        assert_eq!(roll_up_len(&[5]), 0);
        // 1, 1: second < 2*1, roll both.
        assert_eq!(roll_up_len(&[1, 1]), 2);
        // Already geometric: 1, 3, 9, 27.
        assert_eq!(roll_up_len(&[1, 3, 9, 27]), 0);
        // 1, 1, 1, 100: the three small ones go, the big one stays.
        assert_eq!(roll_up_len(&[1, 1, 1, 100]), 3);
        // Empty packs count as one so they are still rolled up.
        assert_eq!(roll_up_len(&[0, 0, 0]), 3);
    }
}
