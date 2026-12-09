//! Packed object storage (ADR-0024).
//!
//! A **pack** is one file holding many objects back to back, plus a sorted
//! **index** that maps each object's digest to its byte range in the pack. A
//! batch of objects becomes two files instead of one file per object, and a
//! read is a binary search in memory plus one positioned read, instead of an
//! `open` per object.
//!
//! Layout under `.omoplata/objects/pack/`:
//!
//! ```text
//! pack-<hex>.pack   "OMOPACK1" | envelope | envelope | ... | sha256(all before)
//! pack-<hex>.idx    "OMOIDX01" | alg u8 | digest_len u8 | 6 zero bytes
//!                   | count u64 | pack_len u64 | pack checksum (32)
//!                   | count x (digest | offset u64 | len u64), digests strictly ascending
//!                   | sha256(all before)
//! ```
//!
//! Integers are big-endian. `<hex>` is the pack checksum. Each envelope is an
//! object's canonical serialization (`"{kind} {len}\0{payload}"`), exactly the
//! bytes a loose file holds, so a read verifies the digest the same way.
//!
//! **Publication rule (K3):** a pack is visible only once its `.idx` exists, and
//! the `.idx` is renamed into place only after the pack and index bytes are
//! durable. The writer is [`PackWriter`]; [`crate::ObjectBatch`] uses it. The
//! index checks ([`validate_index`]) and the lookup ([`search`]) mirror the
//! machine-checked model in `verus/omoplata_pack_model.rs`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::lock::temp_sibling;
use crate::object::{hex_encode, HashAlg, ObjectId};
use crate::{io, StoreError};

/// Magic bytes that open a pack file.
pub(crate) const PACK_MAGIC: &[u8; 8] = b"OMOPACK1";
/// Magic bytes that open a pack index.
pub(crate) const IDX_MAGIC: &[u8; 8] = b"OMOIDX01";
/// Length of the SHA-256 checksums that close packs and indexes.
const SUM_LEN: usize = 32;
/// Index header: magic, alg, `digest_len`, padding, count, `pack_len`, pack sum.
const IDX_HEADER: usize = 8 + 1 + 1 + 6 + 8 + 8 + SUM_LEN;

/// Name of the pack directory under `objects/`.
pub(crate) const PACK_DIR: &str = "pack";

/// Why a pack or index was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackError {
    /// The file does not start with the expected magic bytes.
    #[error("bad magic")]
    Magic,
    /// The index names a hash algorithm this build does not know.
    #[error("unknown hash algorithm code {0}")]
    UnknownAlg(u8),
    /// The index's size does not match its entry count.
    #[error("index length does not match its entry count")]
    Length,
    /// A checksum does not match the bytes it covers.
    #[error("checksum mismatch")]
    Checksum,
    /// Index digests are not strictly ascending (K1).
    #[error("index entries are not strictly sorted")]
    Unsorted,
    /// An entry's byte range falls outside the pack's object region (K1).
    #[error("index entry out of the pack's bounds")]
    Bounds,
    /// The pack file's length differs from the length its index records.
    #[error("pack length differs from its index")]
    PackLength,
}

fn be_u64(bytes: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[..8]);
    u64::from_be_bytes(b)
}

/// A parsed, validated pack index held in memory.
#[derive(Debug)]
pub(crate) struct PackIndex {
    alg: HashAlg,
    digest_len: usize,
    count: usize,
    pack_len: u64,
    /// The whole index file; entries are read in place.
    bytes: Vec<u8>,
}

impl PackIndex {
    const fn entry_len(&self) -> usize {
        self.digest_len + 16
    }

    fn entry(&self, i: usize) -> &[u8] {
        let start = IDX_HEADER + i * self.entry_len();
        &self.bytes[start..start + self.entry_len()]
    }

    fn key(&self, i: usize) -> &[u8] {
        &self.entry(i)[..self.digest_len]
    }

    fn range(&self, i: usize) -> (u64, u64) {
        let e = self.entry(i);
        (
            be_u64(&e[self.digest_len..]),
            be_u64(&e[self.digest_len + 8..]),
        )
    }

    /// Number of objects the index lists.
    pub(crate) const fn len(&self) -> usize {
        self.count
    }

    /// The id of entry `i`.
    pub(crate) fn id(&self, i: usize) -> ObjectId {
        ObjectId::from_parts(self.alg, self.key(i).to_vec())
    }

    /// `(offset, len)` of the object `id` in the pack, if listed (K2).
    pub(crate) fn find(&self, id: &ObjectId) -> Option<(u64, u64)> {
        if id.alg() != self.alg {
            return None;
        }
        search(self.count, |i| self.key(i).cmp(id.digest())).map(|i| self.range(i))
    }

    /// `(offset, len)` of entry `i`.
    pub(crate) fn entry_range(&self, i: usize) -> (u64, u64) {
        self.range(i)
    }

    /// Parse and validate index `bytes` (K1). Does not look at the pack.
    pub(crate) fn parse(bytes: Vec<u8>) -> Result<Self, PackError> {
        if bytes.len() < IDX_HEADER + SUM_LEN || &bytes[..8] != IDX_MAGIC {
            return Err(PackError::Magic);
        }
        let alg = HashAlg::from_code(bytes[8]).ok_or(PackError::UnknownAlg(bytes[8]))?;
        let digest_len = usize::from(bytes[9]);
        if digest_len != alg.digest_len() || bytes[10..16].iter().any(|&b| b != 0) {
            return Err(PackError::Length);
        }
        let count = usize::try_from(be_u64(&bytes[16..])).map_err(|_| PackError::Length)?;
        let pack_len = be_u64(&bytes[24..]);
        let expected = count
            .checked_mul(digest_len + 16)
            .and_then(|n| n.checked_add(IDX_HEADER + SUM_LEN));
        if expected != Some(bytes.len()) {
            return Err(PackError::Length);
        }
        let body = bytes.len() - SUM_LEN;
        if Sha256::digest(&bytes[..body]).as_slice() != &bytes[body..] {
            return Err(PackError::Checksum);
        }
        let index = Self {
            alg,
            digest_len,
            count,
            pack_len,
            bytes,
        };
        validate_index(
            index.count,
            |i| index.key(i),
            |i| index.range(i),
            index.pack_len,
        )?;
        Ok(index)
    }

    /// The checksum of the pack this index describes.
    fn pack_sum(&self) -> &[u8] {
        &self.bytes[32..32 + SUM_LEN]
    }
}

/// K1: entry keys strictly ascending, and every entry's byte range inside the
/// pack's object region `[PACK_MAGIC.len(), pack_len - SUM_LEN)`.
///
/// Mirrors `valid_index` in `verus/omoplata_pack_model.rs`; `validate_index`
/// there is the verified loop this one follows.
pub(crate) fn validate_index<'a>(
    count: usize,
    key: impl Fn(usize) -> &'a [u8],
    range: impl Fn(usize) -> (u64, u64),
    pack_len: u64,
) -> Result<(), PackError> {
    let lo = PACK_MAGIC.len() as u64;
    let Some(hi) = pack_len.checked_sub(SUM_LEN as u64).filter(|&hi| hi >= lo) else {
        return Err(PackError::Bounds);
    };
    for i in 0..count {
        if i > 0 && key(i - 1) >= key(i) {
            return Err(PackError::Unsorted);
        }
        let (off, len) = range(i);
        match off.checked_add(len) {
            Some(end) if off >= lo && end <= hi => {}
            _ => return Err(PackError::Bounds),
        }
    }
    Ok(())
}

/// K2: binary search over `count` strictly ascending keys, where `cmp(i)`
/// compares key `i` to the target. Returns the index of the equal key, if any.
///
/// Mirrors the verified `search` in `verus/omoplata_pack_model.rs`.
pub(crate) fn search(count: usize, cmp: impl Fn(usize) -> std::cmp::Ordering) -> Option<usize> {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match cmp(mid) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(mid),
        }
    }
    None
}

/// A published pack: its validated index and an open handle on its data.
#[derive(Debug)]
pub(crate) struct Pack {
    /// `pack-<hex>` (no extension).
    pub(crate) stem: String,
    pub(crate) index: PackIndex,
    file: File,
}

impl Pack {
    /// Open the pack whose index is at `idx_path`. Returns `Ok(None)` if either
    /// file vanished (a concurrent repack retired it).
    pub(crate) fn open(idx_path: &Path) -> Result<Option<Self>, StoreError> {
        let bytes = match fs::read(idx_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(StoreError::Io {
                    path: idx_path.to_path_buf(),
                    source,
                })
            }
        };
        let corrupt = |e: PackError| StoreError::CorruptPack {
            path: idx_path.to_path_buf(),
            reason: e,
        };
        let index = PackIndex::parse(bytes).map_err(corrupt)?;
        let pack_path = idx_path.with_extension("pack");
        let file = match File::open(&pack_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(StoreError::Io {
                    path: pack_path,
                    source,
                })
            }
        };
        let len = file.metadata().map_err(io(&pack_path))?.len();
        if len != index.pack_len {
            return Err(corrupt(PackError::PackLength));
        }
        let stem = idx_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if stem != format!("pack-{}", hex_encode(index.pack_sum())) {
            return Err(corrupt(PackError::Checksum));
        }
        Ok(Some(Self { stem, index, file }))
    }

    /// Read the raw envelope bytes at `(offset, len)`.
    pub(crate) fn read_range(&self, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
        let len = usize::try_from(len)
            .map_err(|_| std::io::Error::other("pack entry larger than memory"))?;
        let mut buf = vec![0u8; len];
        read_exact_at(&self.file, &mut buf, offset)?;
        Ok(buf)
    }

    /// Read the raw envelope bytes of `id`, if this pack holds it.
    pub(crate) fn read(&self, id: &ObjectId) -> Option<std::io::Result<Vec<u8>>> {
        self.index
            .find(id)
            .map(|(off, len)| self.read_range(off, len))
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "pack truncated",
                ))
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut f = file.try_clone()?;
    f.seek(SeekFrom::Start(offset))?;
    f.read_exact(buf)
}

/// Streams objects into a temporary pack, then writes its index.
///
/// Nothing is visible until [`PackWriter::finish`]'s files are published by
/// the caller (see [`publish`]).
#[derive(Debug)]
pub(crate) struct PackWriter {
    dir: PathBuf,
    tmp_pack: PathBuf,
    out: Option<BufWriter<File>>,
    hasher: Sha256,
    offset: u64,
    alg: HashAlg,
    /// `(digest, offset, len)` in write order.
    entries: Vec<(Vec<u8>, u64, u64)>,
    keys: HashSet<Vec<u8>>,
}

/// A finished pack, written to temp files and not yet published.
#[derive(Debug)]
pub(crate) struct FinishedPack {
    pub(crate) pack: PathBuf,
    pub(crate) idx_tmp: PathBuf,
    pub(crate) idx: PathBuf,
    pub(crate) count: usize,
}

impl PackWriter {
    /// Start a pack under `dir` (`objects/pack`), creating it if needed.
    pub(crate) fn new(dir: &Path, alg: HashAlg) -> Result<Self, StoreError> {
        fs::create_dir_all(dir).map_err(io(dir))?;
        let tmp_pack = temp_sibling(&dir.join("pack"));
        let file = File::create(&tmp_pack).map_err(io(&tmp_pack))?;
        let mut writer = Self {
            dir: dir.to_path_buf(),
            tmp_pack,
            out: Some(BufWriter::with_capacity(1 << 16, file)),
            hasher: Sha256::new(),
            offset: 0,
            alg,
            entries: Vec::new(),
            keys: HashSet::new(),
        };
        writer.put(PACK_MAGIC)?;
        Ok(writer)
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
        let out = self.out.as_mut().ok_or_else(|| StoreError::Io {
            path: self.tmp_pack.clone(),
            source: std::io::Error::other("pack writer already finished"),
        })?;
        out.write_all(bytes).map_err(io(&self.tmp_pack))?;
        self.hasher.update(bytes);
        self.offset += bytes.len() as u64;
        Ok(())
    }

    /// Append one object's canonical bytes under `id`. A repeated id is
    /// skipped. Returns whether it was appended.
    pub(crate) fn add(&mut self, id: &ObjectId, envelope: &[u8]) -> Result<bool, StoreError> {
        debug_assert_eq!(id.alg(), self.alg);
        if !self.keys.insert(id.digest().to_vec()) {
            return Ok(false);
        }
        let offset = self.offset;
        self.put(envelope)?;
        self.entries
            .push((id.digest().to_vec(), offset, envelope.len() as u64));
        Ok(true)
    }

    /// Whether `id` was already added.
    pub(crate) fn contains(&self, id: &ObjectId) -> bool {
        self.keys.contains(id.digest())
    }

    /// Objects added so far.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Close the pack: write its checksum, rename it to its final name (still
    /// invisible: no index exists yet), and write its index to a temp file.
    pub(crate) fn finish(mut self) -> Result<FinishedPack, StoreError> {
        let sum = std::mem::take(&mut self.hasher).finalize();
        let mut out = self.out.take().ok_or_else(|| StoreError::Io {
            path: self.tmp_pack.clone(),
            source: std::io::Error::other("pack writer already finished"),
        })?;
        out.write_all(&sum).map_err(io(&self.tmp_pack))?;
        out.flush().map_err(io(&self.tmp_pack))?;
        drop(out);
        let pack_len = self.offset + SUM_LEN as u64;
        let stem = format!("pack-{}", hex_encode(&sum));
        let pack = self.dir.join(format!("{stem}.pack"));
        let idx = self.dir.join(format!("{stem}.idx"));

        let mut entries = std::mem::take(&mut self.entries);
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let digest_len = self.alg.digest_len();
        let mut bytes =
            Vec::with_capacity(IDX_HEADER + entries.len() * (digest_len + 16) + SUM_LEN);
        bytes.extend_from_slice(IDX_MAGIC);
        bytes.push(self.alg.code());
        bytes.push(u8::try_from(digest_len).map_err(|_| StoreError::Io {
            path: idx.clone(),
            source: std::io::Error::other("digest too long for a pack index"),
        })?);
        bytes.extend_from_slice(&[0u8; 6]);
        bytes.extend_from_slice(&(entries.len() as u64).to_be_bytes());
        bytes.extend_from_slice(&pack_len.to_be_bytes());
        bytes.extend_from_slice(&sum);
        for (digest, off, len) in &entries {
            bytes.extend_from_slice(digest);
            bytes.extend_from_slice(&off.to_be_bytes());
            bytes.extend_from_slice(&len.to_be_bytes());
        }
        let idx_sum = Sha256::digest(&bytes);
        bytes.extend_from_slice(&idx_sum);

        install(&self.tmp_pack, &pack)?;
        let idx_tmp = temp_sibling(&idx);
        fs::write(&idx_tmp, &bytes).map_err(io(&idx_tmp))?;
        Ok(FinishedPack {
            pack,
            idx_tmp,
            idx,
            count: entries.len(),
        })
    }
}

impl Drop for PackWriter {
    fn drop(&mut self) {
        // An unfinished writer publishes nothing.
        if self.out.take().is_some() {
            let _ = fs::remove_file(&self.tmp_pack);
        }
    }
}

/// Publish a finished pack (K3): one barrier over its bytes, then the index
/// rename that makes it visible, then a barrier over the directory entry.
/// Returns the number of barriers run.
pub(crate) fn publish(done: &FinishedPack) -> Result<usize, StoreError> {
    let dir = done.idx.parent().map(Path::to_path_buf).unwrap_or_default();
    let first: [&Path; 3] = [&done.pack, &done.idx_tmp, &dir];
    if let Err(e) = crate::barrier(&first) {
        let _ = fs::remove_file(&done.idx_tmp);
        return Err(e);
    }
    install(&done.idx_tmp, &done.idx)?;
    // The pack directory may itself be new (a legacy repository's first pack),
    // so its entry in `objects/` is synced too before anything can be retired.
    let mut dirs = vec![dir.as_path()];
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(parent);
    }
    crate::barrier(&dirs)?;
    Ok(2)
}

/// Move `tmp` to `dest` **without ever replacing** an existing `dest`.
///
/// Pack and index names are content hashes, so an existing `dest` already
/// holds these exact bytes, possibly published and durable. Replacing it would
/// swap a durable inode for one only flushed to the OS, and a crash could then
/// corrupt objects an earlier commit already published. So `dest` is created
/// with a hard link (which fails if it exists) and `tmp` removed; an existing
/// `dest` is kept as is, and its mtime refreshed so the stale-leftover sweep
/// in `omo repack` (which removes unindexed packs an hour old) cannot remove
/// it before this writer's index names it. Where hard links are unsupported,
/// fall back to a rename only if `dest` does not exist.
fn install(tmp: &Path, dest: &Path) -> Result<(), StoreError> {
    let keep_existing = || {
        if let Ok(f) = File::options().append(true).open(dest) {
            let _ = f.set_modified(SystemTime::now());
        }
        Ok(())
    };
    let result = match fs::hard_link(tmp, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => keep_existing(),
        Err(_) if dest.exists() => keep_existing(),
        Err(_) => fs::rename(tmp, dest).map_err(io(dest)),
    };
    let _ = fs::remove_file(tmp);
    result
}

/// Remove a finished pack that will not be published.
pub(crate) fn discard(done: &FinishedPack) {
    let _ = fs::remove_file(&done.idx_tmp);
    // The pack itself stays: another writer of the same content may be about
    // to publish an index for it. If none does, `omo repack` removes it once
    // it is an hour old.
}

/// Retire a pack: remove its index first (unpublishing it), then its data.
pub(crate) fn retire(dir: &Path, stem: &str) {
    let _ = fs::remove_file(dir.join(format!("{stem}.idx")));
    let _ = fs::remove_file(dir.join(format!("{stem}.pack")));
}

/// Process-wide view of the published packs, shared by clones of a
/// [`crate::Repository`]. Refreshed on a miss so packs published by other
/// processes are found.
#[derive(Debug, Default)]
pub(crate) struct PackCache {
    state: RwLock<CacheState>,
}

#[derive(Debug, Default)]
struct CacheState {
    scanned: bool,
    packs: Vec<Arc<Pack>>,
    /// Pack directory mtime at the last scan, and whether that scan was close
    /// enough to it that a later change could share the timestamp.
    stamp: Option<(SystemTime, bool)>,
}

/// A scan within this window of the directory's mtime may have missed a change
/// that kept the same timestamp, so the next miss rescans regardless.
const RACY_WINDOW: Duration = Duration::from_secs(2);

impl PackCache {
    /// The packs currently known, scanning once on first use.
    pub(crate) fn packs(&self, dir: &Path) -> Result<Vec<Arc<Pack>>, StoreError> {
        {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.scanned {
                return Ok(state.packs.clone());
            }
        }
        self.rescan(dir, true)?;
        Ok(self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .packs
            .clone())
    }

    /// Rescan the pack directory if it may have changed since the last scan
    /// (or unconditionally with `force`). Returns whether the set of packs
    /// changed.
    pub(crate) fn rescan(&self, dir: &Path, force: bool) -> Result<bool, StoreError> {
        let mtime = fs::metadata(dir).and_then(|m| m.modified()).ok();
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !force && state.scanned {
            if let (Some(now), Some((then, racy))) = (mtime, state.stamp) {
                if now == then && !racy {
                    return Ok(false);
                }
            }
        }
        let scan_time = SystemTime::now();
        let mut stems: Vec<PathBuf> = Vec::new();
        match fs::read_dir(dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with("pack-") && name.ends_with(".idx") {
                        stems.push(path);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(StoreError::Io {
                    path: dir.to_path_buf(),
                    source,
                })
            }
        }
        stems.sort();
        let mut packs = Vec::with_capacity(stems.len());
        for idx in &stems {
            let stem = idx
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(known) = state.packs.iter().find(|p| p.stem == stem) {
                packs.push(Arc::clone(known));
            } else if let Some(pack) = Pack::open(idx)? {
                packs.push(Arc::new(pack));
            }
        }
        let changed = packs.len() != state.packs.len()
            || packs
                .iter()
                .zip(&state.packs)
                .any(|(a, b)| a.stem != b.stem);
        state.packs = packs;
        state.scanned = true;
        state.stamp = mtime.map(|m| {
            let racy = scan_time
                .duration_since(m)
                .map_or(true, |age| age < RACY_WINDOW);
            (m, racy)
        });
        Ok(changed)
    }

    /// Record a pack this process just published, so it is found without a
    /// rescan.
    pub(crate) fn add(&self, pack: Pack) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.packs.iter().any(|p| p.stem == pack.stem) {
            state.packs.push(Arc::new(pack));
        }
    }

    /// Forget packs that this process retired.
    pub(crate) fn remove(&self, stems: &[String]) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.packs.retain(|p| !stems.contains(&p.stem));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{Blob, Object};
    use tempfile::tempdir;

    fn obj(bytes: &[u8]) -> (ObjectId, Vec<u8>) {
        let o = Object::Blob(Blob::new(bytes.to_vec()));
        (o.id(), o.serialize())
    }

    fn write_pack(dir: &Path, objs: &[&[u8]]) -> FinishedPack {
        let mut w = PackWriter::new(dir, HashAlg::Sha256).unwrap();
        for b in objs {
            let (id, env) = obj(b);
            w.add(&id, &env).unwrap();
        }
        let done = w.finish().unwrap();
        publish(&done).unwrap();
        done
    }

    #[test]
    fn round_trip_and_lookup() {
        let dir = tempdir().unwrap();
        let done = write_pack(dir.path(), &[b"one", b"two", b"three"]);
        assert_eq!(done.count, 3);
        let pack = Pack::open(&done.idx).unwrap().unwrap();
        for b in [&b"one"[..], b"two", b"three"] {
            let (id, env) = obj(b);
            assert_eq!(pack.read(&id).unwrap().unwrap(), env);
        }
        assert!(pack.read(&obj(b"four").0).is_none());
    }

    #[test]
    fn duplicate_adds_are_skipped() {
        let dir = tempdir().unwrap();
        let mut w = PackWriter::new(dir.path(), HashAlg::Sha256).unwrap();
        let (id, env) = obj(b"x");
        assert!(w.add(&id, &env).unwrap());
        assert!(!w.add(&id, &env).unwrap());
        assert_eq!(w.finish().unwrap().count, 1);
    }

    #[test]
    fn empty_pack_is_valid() {
        let dir = tempdir().unwrap();
        let done = write_pack(dir.path(), &[]);
        let pack = Pack::open(&done.idx).unwrap().unwrap();
        assert_eq!(pack.index.len(), 0);
    }

    /// Codex P1 on PR 56: a second writer of the same pack must not replace
    /// the published (durable) files with its own unsynced copies.
    #[test]
    #[cfg(unix)]
    fn identical_pack_does_not_replace_a_published_one() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempdir().unwrap();
        let first = write_pack(dir.path(), &[b"same", b"bytes"]);
        let inode = |p: &Path| fs::metadata(p).unwrap().ino();
        let (pack_ino, idx_ino) = (inode(&first.pack), inode(&first.idx));
        let second = write_pack(dir.path(), &[b"same", b"bytes"]);
        assert_eq!(second.pack, first.pack);
        assert_eq!(inode(&first.pack), pack_ino);
        assert_eq!(inode(&first.idx), idx_ino);
        assert!(Pack::open(&first.idx).unwrap().is_some());
        // No temp files are left behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn dropped_writer_leaves_nothing() {
        let dir = tempdir().unwrap();
        {
            let mut w = PackWriter::new(dir.path(), HashAlg::Sha256).unwrap();
            let (id, env) = obj(b"gone");
            w.add(&id, &env).unwrap();
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn corrupt_index_is_refused() {
        let dir = tempdir().unwrap();
        let done = write_pack(dir.path(), &[b"a", b"b"]);
        let mut bytes = fs::read(&done.idx).unwrap();
        let n = bytes.len();
        bytes[n - 40] ^= 1;
        fs::write(&done.idx, &bytes).unwrap();
        assert!(matches!(
            Pack::open(&done.idx),
            Err(StoreError::CorruptPack {
                reason: PackError::Checksum,
                ..
            })
        ));
    }

    #[test]
    fn truncated_pack_is_refused() {
        let dir = tempdir().unwrap();
        let done = write_pack(dir.path(), &[b"a"]);
        let bytes = fs::read(&done.pack).unwrap();
        fs::write(&done.pack, &bytes[..bytes.len() - 1]).unwrap();
        assert!(matches!(
            Pack::open(&done.idx),
            Err(StoreError::CorruptPack {
                reason: PackError::PackLength,
                ..
            })
        ));
    }

    #[test]
    fn missing_pack_data_is_skipped() {
        let dir = tempdir().unwrap();
        let done = write_pack(dir.path(), &[b"a"]);
        fs::remove_file(&done.pack).unwrap();
        assert!(Pack::open(&done.idx).unwrap().is_none());
    }

    #[test]
    fn validate_rejects_unsorted_and_out_of_bounds() {
        let keys: Vec<&[u8]> = vec![b"b", b"a"];
        assert_eq!(
            validate_index(2, |i| keys[i], |_| (8, 1), 100),
            Err(PackError::Unsorted)
        );
        let keys: Vec<&[u8]> = vec![b"a", b"a"];
        assert_eq!(
            validate_index(2, |i| keys[i], |_| (8, 1), 100),
            Err(PackError::Unsorted)
        );
        let keys: Vec<&[u8]> = vec![b"a"];
        assert_eq!(
            validate_index(1, |i| keys[i], |_| (7, 1), 100),
            Err(PackError::Bounds)
        );
        assert_eq!(
            validate_index(1, |i| keys[i], |_| (8, 61), 100),
            Err(PackError::Bounds)
        );
        assert_eq!(
            validate_index(1, |i| keys[i], |_| (u64::MAX, 2), 100),
            Err(PackError::Bounds)
        );
        assert_eq!(validate_index(1, |i| keys[i], |_| (8, 60), 100), Ok(()));
        assert_eq!(
            validate_index(0, |i| keys[i], |_| (0, 0), 10),
            Err(PackError::Bounds)
        );
    }

    #[test]
    fn search_finds_exactly_the_present_keys() {
        let keys = [1u32, 3, 5, 7, 9];
        for k in 0..11u32 {
            let found = search(keys.len(), |i| keys[i].cmp(&k));
            assert_eq!(found, keys.iter().position(|&x| x == k));
        }
        assert_eq!(search(0, |_| std::cmp::Ordering::Equal), None);
    }

    #[test]
    fn cache_sees_packs_from_other_handles() {
        let dir = tempdir().unwrap();
        let cache = PackCache::default();
        assert!(cache.packs(dir.path()).unwrap().is_empty());
        write_pack(dir.path(), &[b"late"]);
        assert!(cache.rescan(dir.path(), false).unwrap());
        assert_eq!(cache.packs(dir.path()).unwrap().len(), 1);
    }
}
