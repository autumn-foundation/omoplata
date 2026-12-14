//! Deleting objects that nothing names any more (ADR-0029).
//!
//! [`Repository::collect`] is the sweep half of `omo gc`: the caller (the
//! `omoplata-work` crate, which knows where ids are recorded) marks the live
//! set, and the store drops every other object that is older than a grace
//! period. The sweep reuses the repack order that
//! `verus/omoplata_pack_model.rs` proves keeps every kept object visible
//! (K4): the survivors of every old pack and every old loose file are copied
//! into one new pack, the pack is published, and only then are the sources
//! retired. `verus/omoplata_gc_model.rs` proves the sweep keeps every live
//! object and every young one (S3, S4).
//!
//! Young objects are kept whether or not they are live, because a writer
//! stores objects before it records the operation that names them. A writer
//! that finds an object already stored as a loose file refreshes its mtime,
//! so re-using an old object restarts its grace period; one already in a pack
//! does not (see ADR-0029 for that window).

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::object::ObjectId;
use crate::pack::{Pack, REPACK_LEVEL};
use crate::{Repository, StoreError};

/// What [`Repository::collect`] found and did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CollectStats {
    /// Distinct objects the store held before the sweep.
    pub objects: usize,
    /// Distinct objects removed (or that would be, on a dry run).
    pub removed: usize,
    /// Stored bytes those objects took: loose file sizes plus their packed
    /// sizes. An object stored twice counts both copies.
    pub removed_bytes: u64,
    /// Unreachable objects kept because they are younger than the grace
    /// period.
    pub young: usize,
    /// Packs retired by the rewrite.
    pub packs_removed: usize,
    /// Loose files removed by the rewrite (live ones are packed first).
    pub loose_removed: usize,
    /// File stem of the pack the survivors were written to, if any.
    pub pack: Option<String>,
}

fn age(path: &Path, now: SystemTime) -> Option<Duration> {
    let modified = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    // A clock that went backwards reads as brand new: keep it.
    Some(now.duration_since(modified).unwrap_or(Duration::ZERO))
}

impl Repository {
    /// Remove every object that is not in `live` and is older than `grace`
    /// (by its loose file's or its pack's modification time). With `dry_run`
    /// nothing is changed and the stats say what would go.
    ///
    /// Holds the repack lock, so it never runs alongside `omo repack` or a
    /// batch roll-up. Callers that compute `live` from refs should also hold
    /// the repository lock ([`Repository::lock`]) so no operation naming an
    /// object is recorded between the mark and this sweep.
    ///
    /// # Errors
    /// [`StoreError::Integrity`] if a kept object's bytes do not match its id
    /// (nothing is removed then), [`StoreError::CorruptPack`] for an invalid
    /// index, or [`StoreError::Io`].
    pub fn collect(
        &self,
        live: &HashSet<ObjectId>,
        grace: Duration,
        dry_run: bool,
    ) -> Result<CollectStats, StoreError> {
        let _lock = self.repack_lock(true)?;
        let dir = self.pack_dir();
        self.packs.rescan(&dir, true)?;
        let now = SystemTime::now();
        let is_young = |path: &Path| age(path, now).is_none_or(|a| a < grace);

        let mut stats = CollectStats::default();
        let mut all: HashSet<ObjectId> = HashSet::new();
        let mut young: HashSet<ObjectId> = HashSet::new();
        let mut dead: HashSet<ObjectId> = HashSet::new();

        let mut old_packs: Vec<Arc<Pack>> = Vec::new();
        for p in self.packs.packs(&dir)? {
            let idx = dir.join(format!("{}.idx", p.stem));
            let pack_young = is_young(&idx);
            let mut has_dead = false;
            for i in 0..p.index.len() {
                let id = p.index.id(i);
                all.insert(id.clone());
                if live.contains(&id) {
                    continue;
                }
                if pack_young {
                    young.insert(id);
                } else {
                    stats.removed_bytes += p.index.entry_range(i).len;
                    dead.insert(id);
                    has_dead = true;
                }
            }
            if has_dead {
                old_packs.push(p);
            }
        }
        let mut old_loose = Vec::new();
        for (id, path) in self.loose_objects()? {
            all.insert(id.clone());
            if live.contains(&id) {
                continue;
            }
            if is_young(&path) {
                young.insert(id);
            } else {
                stats.removed_bytes += fs::metadata(&path).map_or(0, |m| m.len());
                dead.insert(id.clone());
                old_loose.push((id, path));
            }
        }
        // A copy that is young anywhere keeps the object: it is not removed,
        // only its old copies are dropped.
        dead.retain(|id| !young.contains(id));
        stats.objects = all.len();
        stats.removed = dead.len();
        stats.young = young.len();
        if dry_run || (old_packs.is_empty() && old_loose.is_empty()) {
            return Ok(stats);
        }
        let folded = self.fold(&old_packs, &old_loose, REPACK_LEVEL, &|id| {
            live.contains(id) || young.contains(id)
        })?;
        stats.packs_removed = folded.packs_removed;
        stats.loose_removed = folded.loose_removed;
        stats.pack = folded.pack;
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{Blob, Object};

    fn blob(b: &[u8]) -> Object {
        Object::Blob(Blob::new(b.to_vec()))
    }

    #[test]
    fn keeps_live_and_young_and_drops_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let live = repo.write_object(&blob(b"live")).unwrap();
        let dead = repo.write_object(&blob(b"dead")).unwrap();
        let mut batch = repo.batch();
        let packed_live = batch.write(&blob(b"packed live")).unwrap();
        let packed_dead = batch.write(&blob(b"packed dead")).unwrap();
        batch.commit().unwrap();

        let keep: HashSet<ObjectId> = [live.clone(), packed_live.clone()].into();

        // Everything is young under a long grace period: nothing goes.
        let s = repo
            .collect(&keep, Duration::from_secs(3600), false)
            .unwrap();
        assert_eq!((s.removed, s.young), (0, 2));
        assert!(repo.has_object(&dead) && repo.has_object(&packed_dead));

        // A dry run reports without changing anything.
        let s = repo.collect(&keep, Duration::ZERO, true).unwrap();
        assert_eq!((s.objects, s.removed), (4, 2));
        assert!(repo.has_object(&dead) && repo.has_object(&packed_dead));

        let s = repo.collect(&keep, Duration::ZERO, false).unwrap();
        assert_eq!(s.removed, 2);
        assert!(s.removed_bytes > 0);
        assert!(repo.has_object(&live) && repo.has_object(&packed_live));
        assert!(!repo.has_object(&dead) && !repo.has_object(&packed_dead));
        assert_eq!(repo.read_object(&live).unwrap(), blob(b"live"));

        // Collecting again finds nothing more.
        let s = repo.collect(&keep, Duration::ZERO, false).unwrap();
        assert_eq!(s.removed, 0);
        assert!(repo.has_object(&live) && repo.has_object(&packed_live));
    }

    #[test]
    fn an_all_dead_store_writes_no_pack() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let mut batch = repo.batch();
        batch.write(&blob(b"a")).unwrap();
        batch.write(&blob(b"b")).unwrap();
        batch.commit().unwrap();
        repo.write_object(&blob(b"c")).unwrap();
        let s = repo
            .collect(&HashSet::new(), Duration::ZERO, false)
            .unwrap();
        assert_eq!(s.removed, 3);
        assert_eq!(s.pack, None);
        let counts = repo.object_counts().unwrap();
        assert_eq!((counts.loose, counts.packs), (0, 0));
    }

    #[test]
    fn rewriting_a_loose_object_restarts_its_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let id = repo.write_object(&blob(b"again")).unwrap();
        let path = repo.object_path(&id);
        let old = SystemTime::now() - Duration::from_secs(7200);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        // A second write of the same content finds it and refreshes it.
        repo.write_object(&blob(b"again")).unwrap();
        let s = repo
            .collect(&HashSet::new(), Duration::from_secs(3600), false)
            .unwrap();
        assert_eq!((s.removed, s.young), (0, 1));
        assert!(repo.has_object(&id));
    }

    #[test]
    fn a_stale_handle_rewrites_an_object_another_handle_collected() {
        let dir = tempfile::tempdir().unwrap();
        let a = Repository::init(dir.path()).unwrap();
        let mut batch = a.batch();
        let id = batch.write(&blob(b"collected elsewhere")).unwrap();
        batch.commit().unwrap();
        // `a` has the pack cached; `b` collects it.
        assert!(a.has_object(&id));
        let b = Repository::open(dir.path()).unwrap();
        b.collect(&HashSet::new(), Duration::ZERO, false).unwrap();
        // Writing through the stale handle must store the object again.
        assert_eq!(a.write_object(&blob(b"collected elsewhere")).unwrap(), id);
        let fresh = Repository::open(dir.path()).unwrap();
        assert_eq!(
            fresh.read_object(&id).unwrap(),
            blob(b"collected elsewhere")
        );
    }
}
