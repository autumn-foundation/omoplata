//! Packed object storage (ADR-0024; compressed entries, ADR-0027).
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
//! pack-<hex>.idx    "OMOIDX02" | alg u8 | digest_len u8 | 6 zero bytes
//!                   | count u64 | pack_len u64 | pack checksum (32)
//!                   | count x (digest | offset u64 | len u64 | raw u64),
//!                     digests strictly ascending
//!                   | sha256(all before)
//! ```
//!
//! Integers are big-endian. `<hex>` is the pack checksum. Each envelope is an
//! object's canonical serialization (`"{kind} {len}\0{payload}"`), exactly the
//! bytes a loose file holds. An entry stores `len` bytes in the pack and
//! decodes to a `raw`-byte envelope: `len == raw` means stored as is,
//! `len < raw` means raw-deflated (ADR-0027). The digest is checked on the
//! decoded envelope, so a read verifies exactly as a loose read does.
//! Version-1 indexes (`OMOIDX01`, ADR-0024) have no `raw` column; every entry
//! is stored as is, and they stay readable.
//!
//! **Publication rule (K3):** a pack is visible only once its `.idx` exists, and
//! the `.idx` is renamed into place only after the pack and index bytes are
//! durable. The writer is [`PackWriter`]; [`crate::ObjectBatch`] uses it. The
//! index checks ([`validate_index`]) and the lookup ([`search`]) mirror the
//! machine-checked model in `verus/omoplata_pack_model.rs`; the codec bound,
//! [`inflate_exact`] and the writer's choice of form mirror
//! `verus/omoplata_pack_codec_model.rs` (K7-K10).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use sha2::{Digest, Sha256};

use crate::lock::temp_sibling;
use crate::object::{hex_encode, HashAlg, ObjectId};
use crate::{io, StoreError};

/// Magic bytes that open a pack file.
pub(crate) const PACK_MAGIC: &[u8; 8] = b"OMOPACK1";
/// Magic bytes that open a version-1 pack index (ADR-0024: no `raw` column).
pub(crate) const IDX_MAGIC_V1: &[u8; 8] = b"OMOIDX01";
/// Magic bytes that open a version-2 pack index (ADR-0027), the one written.
pub(crate) const IDX_MAGIC: &[u8; 8] = b"OMOIDX02";
/// Deflate's worst-case expansion ratio: no deflate stream decodes to more
/// than this many bytes per stored byte (plus [`CODEC_SLACK`]). K7 refuses
/// any entry claiming more, which bounds every decode buffer by a fixed
/// multiple of the pack's size.
pub(crate) const MAX_RATIO: u64 = 1032;
/// Allowance for a stream too short for [`MAX_RATIO`] to dominate.
pub(crate) const CODEC_SLACK: u64 = 64;
/// Deflate level for packs written on the hot path (batches and their
/// roll-ups): fastest, since every snapshot, import and fetch pays it.
pub(crate) const BATCH_LEVEL: Compression = Compression::new(1);
/// Deflate level for an explicit `omo repack`, which a user runs as
/// maintenance and waits for: zlib's default trade-off.
pub(crate) const REPACK_LEVEL: Compression = Compression::new(6);
/// Envelopes shorter than this are never deflated: a raw deflate stream has a
/// few bytes of fixed cost, so they would not shrink.
const MIN_DEFLATE: usize = 32;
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
    /// An entry's stored and decoded lengths break the codec bound (K7).
    #[error("index entry's decoded length is out of the codec's bounds")]
    Codec,
    /// A deflated entry did not inflate to exactly its recorded length (K8).
    #[error("pack entry does not inflate to its recorded length")]
    Inflate,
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
    /// 1 (`OMOIDX01`) or 2 (`OMOIDX02`).
    version: u8,
    digest_len: usize,
    count: usize,
    pack_len: u64,
    /// The whole index file; entries are read in place.
    bytes: Vec<u8>,
}

impl PackIndex {
    const fn entry_len(&self) -> usize {
        entry_len(self.version, self.digest_len)
    }

    fn entry(&self, i: usize) -> &[u8] {
        let start = IDX_HEADER + i * self.entry_len();
        &self.bytes[start..start + self.entry_len()]
    }

    fn key(&self, i: usize) -> &[u8] {
        &self.entry(i)[..self.digest_len]
    }

    fn range(&self, i: usize) -> Span {
        let e = self.entry(i);
        let len = be_u64(&e[self.digest_len + 8..]);
        Span {
            off: be_u64(&e[self.digest_len..]),
            len,
            raw: if self.version == 1 {
                len
            } else {
                be_u64(&e[self.digest_len + 16..])
            },
        }
    }

    /// Whether this index is the version this build writes (2): a version-1
    /// pack is rewritten, compressed, by the next `omo repack`.
    pub(crate) const fn is_current(&self) -> bool {
        self.version == 2
    }

    /// Number of objects the index lists.
    pub(crate) const fn len(&self) -> usize {
        self.count
    }

    /// The id of entry `i`.
    pub(crate) fn id(&self, i: usize) -> ObjectId {
        ObjectId::from_parts(self.alg, self.key(i).to_vec())
    }

    /// Where the object `id` lies in the pack, if listed (K2).
    pub(crate) fn find(&self, id: &ObjectId) -> Option<Span> {
        if id.alg() != self.alg {
            return None;
        }
        search(self.count, |i| self.key(i).cmp(id.digest())).map(|i| self.range(i))
    }

    /// Where entry `i` lies in the pack.
    pub(crate) fn entry_range(&self, i: usize) -> Span {
        self.range(i)
    }

    /// Bytes the entries take in the pack, and bytes they decode to.
    pub(crate) fn sizes(&self) -> (u64, u64) {
        (0..self.count).fold((0, 0), |(stored, raw), i| {
            let span = self.range(i);
            (stored + span.len, raw + span.raw)
        })
    }

    /// Parse and validate index `bytes` (K1). Does not look at the pack.
    pub(crate) fn parse(bytes: Vec<u8>) -> Result<Self, PackError> {
        if bytes.len() < IDX_HEADER + SUM_LEN {
            return Err(PackError::Magic);
        }
        let version = match &bytes[..8] {
            m if m == IDX_MAGIC => 2,
            m if m == IDX_MAGIC_V1 => 1,
            _ => return Err(PackError::Magic),
        };
        let alg = HashAlg::from_code(bytes[8]).ok_or(PackError::UnknownAlg(bytes[8]))?;
        let digest_len = usize::from(bytes[9]);
        if digest_len != alg.digest_len() || bytes[10..16].iter().any(|&b| b != 0) {
            return Err(PackError::Length);
        }
        let count = usize::try_from(be_u64(&bytes[16..])).map_err(|_| PackError::Length)?;
        let pack_len = be_u64(&bytes[24..]);
        let expected = count
            .checked_mul(entry_len(version, digest_len))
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
            version,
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

/// Bytes one index entry takes: digest, offset, stored length, and (version 2)
/// decoded length.
const fn entry_len(version: u8, digest_len: usize) -> usize {
    if version == 1 {
        digest_len + 16
    } else {
        digest_len + 24
    }
}

/// Where an entry lies in its pack: `len` bytes at `off`, decoding to a
/// `raw`-byte envelope (`len == raw`: stored as is; `len < raw`: deflated).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) off: u64,
    pub(crate) len: u64,
    pub(crate) raw: u64,
}

impl Span {
    /// Whether the entry is stored deflated.
    pub(crate) const fn deflated(self) -> bool {
        self.len < self.raw
    }
}

/// K7's codec bound: `len <= raw <= len * MAX_RATIO + CODEC_SLACK`
/// (saturating). Mirrors `check_codec` in `verus/omoplata_pack_codec_model.rs`.
pub(crate) const fn codec_bound(len: u64, raw: u64) -> bool {
    raw >= len && raw <= len.saturating_mul(MAX_RATIO).saturating_add(CODEC_SLACK)
}

/// K1 + K7: entry keys strictly ascending, every entry's byte range inside the
/// pack's object region `[PACK_MAGIC.len(), pack_len - SUM_LEN)`, and every
/// entry within the codec bound.
///
/// Mirrors `valid_index` in `verus/omoplata_pack_model.rs` and
/// `valid_index_v2` in `verus/omoplata_pack_codec_model.rs`;
/// `validate_index_v2` there is the verified loop this one follows.
pub(crate) fn validate_index<'a>(
    count: usize,
    key: impl Fn(usize) -> &'a [u8],
    range: impl Fn(usize) -> Span,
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
        let Span { off, len, raw } = range(i);
        match off.checked_add(len) {
            Some(end) if off >= lo && end <= hi => {}
            _ => return Err(PackError::Bounds),
        }
        if !codec_bound(len, raw) {
            return Err(PackError::Codec);
        }
    }
    Ok(())
}

/// Raw-deflate `envelope`. Returns `None` when the result would not be
/// strictly shorter or would break the codec bound: the writer then stores
/// the envelope as is (K10, `choose_form` in the codec model).
pub(crate) fn deflate_if_smaller(envelope: &[u8], level: Compression) -> Option<Vec<u8>> {
    if envelope.len() < MIN_DEFLATE {
        return None;
    }
    let mut c = Compress::new(level, false);
    // Only a strictly shorter result is kept, so the buffer never needs to
    // grow past the envelope's length: running out of room means "keep raw".
    let mut out = Vec::with_capacity(envelope.len() - 1);
    match c.compress_vec(envelope, &mut out, FlushCompress::Finish) {
        Ok(Status::StreamEnd) => {}
        _ => return None,
    }
    let shorter = out.len() < envelope.len() && c.total_in() == envelope.len() as u64;
    (shorter && codec_bound(out.len() as u64, envelope.len() as u64)).then_some(out)
}

/// K8: inflate a raw-deflate `stored` into exactly `raw` bytes. The buffer is
/// allocated at `raw` (bounded by K7) and never grown; the stream must end
/// there and consume every stored byte. Anything else is `None`.
pub(crate) fn inflate_exact(stored: &[u8], raw: u64) -> Option<Vec<u8>> {
    let raw = usize::try_from(raw).ok()?;
    let mut out = Vec::with_capacity(raw);
    let mut d = Decompress::new(false);
    let ended = matches!(
        d.decompress_vec(stored, &mut out, FlushDecompress::Finish),
        Ok(Status::StreamEnd)
    );
    // The buffer may fill exactly as the last block's data ends but before
    // its end-of-block code is read; one more call with no room left must
    // then end the stream without producing anything.
    let ended = ended
        || (out.len() == raw
            && d.total_in() < stored.len() as u64
            && matches!(
                d.decompress_vec(
                    &stored[usize::try_from(d.total_in()).ok()?..],
                    &mut out,
                    FlushDecompress::Finish
                ),
                Ok(Status::StreamEnd)
            ));
    let accepted = ended && d.total_in() == stored.len() as u64 && out.len() == raw;
    accepted.then_some(out)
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
    path: PathBuf,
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
        Ok(Some(Self {
            stem,
            index,
            file,
            path: pack_path,
        }))
    }

    /// The envelope an entry decodes to: its stored bytes, inflated if
    /// deflated (K8). The caller still checks the digest (K9).
    pub(crate) fn read_span(&self, span: Span) -> Result<Vec<u8>, StoreError> {
        let len = usize::try_from(span.len).map_err(|_| StoreError::Io {
            path: self.path.clone(),
            source: std::io::Error::other("pack entry larger than memory"),
        })?;
        let mut buf = vec![0u8; len];
        read_exact_at(&self.file, &mut buf, span.off).map_err(io(&self.path))?;
        if !span.deflated() {
            return Ok(buf);
        }
        inflate_exact(&buf, span.raw).ok_or_else(|| StoreError::CorruptPack {
            path: self.path.clone(),
            reason: PackError::Inflate,
        })
    }

    /// The envelope of `id`, if this pack holds it.
    pub(crate) fn read(&self, id: &ObjectId) -> Option<Result<Vec<u8>, StoreError>> {
        self.index.find(id).map(|span| self.read_span(span))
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
    level: Compression,
    /// `(digest, span)` in write order.
    entries: Vec<(Vec<u8>, Span)>,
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
            level: BATCH_LEVEL,
            entries: Vec::new(),
            keys: HashSet::new(),
        };
        writer.put(PACK_MAGIC)?;
        Ok(writer)
    }

    /// Deflate at `level` instead of [`BATCH_LEVEL`].
    pub(crate) const fn with_level(mut self, level: Compression) -> Self {
        self.level = level;
        self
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

    /// Append one object's canonical bytes under `id`, deflated when that is
    /// strictly shorter (K10). A repeated id is skipped. Returns whether it
    /// was appended.
    pub(crate) fn add(&mut self, id: &ObjectId, envelope: &[u8]) -> Result<bool, StoreError> {
        debug_assert_eq!(id.alg(), self.alg);
        if !self.keys.insert(id.digest().to_vec()) {
            return Ok(false);
        }
        let off = self.offset;
        let deflated = deflate_if_smaller(envelope, self.level);
        let stored = deflated.as_deref().unwrap_or(envelope);
        self.put(stored)?;
        self.entries.push((
            id.digest().to_vec(),
            Span {
                off,
                len: stored.len() as u64,
                raw: envelope.len() as u64,
            },
        ));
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
            Vec::with_capacity(IDX_HEADER + entries.len() * entry_len(2, digest_len) + SUM_LEN);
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
        for (digest, span) in &entries {
            bytes.extend_from_slice(digest);
            bytes.extend_from_slice(&span.off.to_be_bytes());
            bytes.extend_from_slice(&span.len.to_be_bytes());
            bytes.extend_from_slice(&span.raw.to_be_bytes());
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
    if is_v1_index(&done.idx) {
        // Migration of a pack whose bytes did not change (nothing in it
        // deflates, ADR-0027): the pack name is the same, so `install` would
        // keep the old version-1 index and the migration would never finish.
        // Both indexes describe the same durable pack bytes and the new one is
        // already durable, so an atomic replace leaves a valid index either way.
        fs::rename(&done.idx_tmp, &done.idx).map_err(io(&done.idx))?;
    } else {
        install(&done.idx_tmp, &done.idx)?;
    }
    // The pack directory may itself be new (a legacy repository's first pack),
    // so its entry in `objects/` is synced too before anything can be retired.
    let mut dirs = vec![dir.as_path()];
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(parent);
    }
    crate::barrier(&dirs)?;
    Ok(2)
}

/// Whether `idx` exists and is a version-1 index.
fn is_v1_index(idx: &Path) -> bool {
    use std::io::Read as _;
    let mut magic = [0u8; 8];
    File::open(idx)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok_and(|()| &magic == IDX_MAGIC_V1)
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

    const fn span(off: u64, len: u64) -> Span {
        Span { off, len, raw: len }
    }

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
            validate_index(2, |i| keys[i], |_| span(8, 1), 100),
            Err(PackError::Unsorted)
        );
        let keys: Vec<&[u8]> = vec![b"a", b"a"];
        assert_eq!(
            validate_index(2, |i| keys[i], |_| span(8, 1), 100),
            Err(PackError::Unsorted)
        );
        let keys: Vec<&[u8]> = vec![b"a"];
        assert_eq!(
            validate_index(1, |i| keys[i], |_| span(7, 1), 100),
            Err(PackError::Bounds)
        );
        assert_eq!(
            validate_index(1, |i| keys[i], |_| span(8, 61), 100),
            Err(PackError::Bounds)
        );
        assert_eq!(
            validate_index(1, |i| keys[i], |_| span(u64::MAX, 2), 100),
            Err(PackError::Bounds)
        );
        assert_eq!(validate_index(1, |i| keys[i], |_| span(8, 60), 100), Ok(()));
        assert_eq!(
            validate_index(0, |i| keys[i], |_| span(0, 0), 10),
            Err(PackError::Bounds)
        );
    }

    /// Bytes that deflate well: a source-like file repeated.
    fn compressible() -> Vec<u8> {
        b"fn main() { println!(\"hello, omoplata\"); }\n".repeat(200)
    }

    /// Bytes that do not deflate: a xorshift stream.
    fn incompressible(n: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect()
    }

    #[test]
    fn compressible_objects_are_stored_deflated() {
        let dir = tempdir().unwrap();
        let big = compressible();
        let done = write_pack(dir.path(), &[&big]);
        let pack = Pack::open(&done.idx).unwrap().unwrap();
        let (id, env) = obj(&big);
        let span = pack.index.find(&id).unwrap();
        assert!(span.deflated());
        assert_eq!(span.raw, env.len() as u64);
        assert!(span.len * 10 < span.raw, "{span:?}");
        assert_eq!(pack.read(&id).unwrap().unwrap(), env);
        assert!(fs::metadata(&done.pack).unwrap().len() < env.len() as u64 / 10);
    }

    #[test]
    fn incompressible_and_tiny_objects_are_stored_as_is() {
        let dir = tempdir().unwrap();
        let noise = incompressible(4096);
        let done = write_pack(dir.path(), &[&noise, b"x"]);
        let pack = Pack::open(&done.idx).unwrap().unwrap();
        for b in [&noise[..], b"x"] {
            let (id, env) = obj(b);
            let span = pack.index.find(&id).unwrap();
            assert!(!span.deflated());
            assert_eq!(span.len, env.len() as u64);
            assert_eq!(pack.read(&id).unwrap().unwrap(), env);
        }
    }

    /// Rewrite a v2 index whose entries are all stored as is into the v1
    /// layout ADR-0024 wrote.
    fn downgrade_index(idx: &Path) {
        let bytes = fs::read(idx).unwrap();
        let index = PackIndex::parse(bytes.clone()).unwrap();
        let mut out = bytes[..IDX_HEADER].to_vec();
        out[..8].copy_from_slice(IDX_MAGIC_V1);
        for i in 0..index.len() {
            let span = index.entry_range(i);
            assert!(!span.deflated());
            out.extend_from_slice(index.key(i));
            out.extend_from_slice(&span.off.to_be_bytes());
            out.extend_from_slice(&span.len.to_be_bytes());
        }
        let sum = Sha256::digest(&out);
        out.extend_from_slice(&sum);
        fs::write(idx, out).unwrap();
    }

    #[test]
    fn version_one_indexes_stay_readable() {
        let dir = tempdir().unwrap();
        let done = write_pack(dir.path(), &[b"old", b"pack"]);
        downgrade_index(&done.idx);
        let pack = Pack::open(&done.idx).unwrap().unwrap();
        assert_eq!(pack.index.version, 1);
        for b in [&b"old"[..], b"pack"] {
            let (id, env) = obj(b);
            assert_eq!(pack.read(&id).unwrap().unwrap(), env);
        }
    }

    #[test]
    fn codec_bound_is_enforced_by_validation() {
        let keys: Vec<&[u8]> = vec![b"a"];
        let with_raw = |raw| {
            move |_| Span {
                off: 8,
                len: 10,
                raw,
            }
        };
        assert_eq!(validate_index(1, |i| keys[i], with_raw(10), 100), Ok(()));
        assert_eq!(
            validate_index(1, |i| keys[i], with_raw(10 * MAX_RATIO + CODEC_SLACK), 100),
            Ok(())
        );
        assert_eq!(
            validate_index(
                1,
                |i| keys[i],
                with_raw(10 * MAX_RATIO + CODEC_SLACK + 1),
                100
            ),
            Err(PackError::Codec)
        );
        assert_eq!(
            validate_index(1, |i| keys[i], with_raw(9), 100),
            Err(PackError::Codec)
        );
        assert!(codec_bound(u64::MAX, u64::MAX));
        assert!(!codec_bound(u64::MAX, u64::MAX - 1));
    }

    #[test]
    fn inflate_refuses_wrong_lengths_and_trailing_bytes() {
        let raw = compressible();
        let z = deflate_if_smaller(&raw, Compression::fast()).unwrap();
        let n = raw.len() as u64;
        assert_eq!(inflate_exact(&z, n).as_deref(), Some(&raw[..]));
        assert_eq!(inflate_exact(&z, n - 1), None);
        assert_eq!(inflate_exact(&z, n + 1), None);
        let mut trailing = z.clone();
        trailing.push(0);
        assert_eq!(inflate_exact(&trailing, n), None);
        assert_eq!(inflate_exact(&z[..z.len() - 1], n), None);
        assert_eq!(inflate_exact(b"not deflate at all", n), None);
    }

    #[test]
    fn corrupt_deflated_entry_is_an_error_not_wrong_bytes() {
        let dir = tempdir().unwrap();
        let big = compressible();
        let done = write_pack(dir.path(), &[&big]);
        let (id, env) = obj(&big);
        let span = Pack::open(&done.idx)
            .unwrap()
            .unwrap()
            .index
            .find(&id)
            .unwrap();
        let mut bytes = fs::read(&done.pack).unwrap();
        for k in 0..span.len {
            let at = usize::try_from(span.off + k).unwrap();
            bytes[at] ^= 0x55;
            fs::write(&done.pack, &bytes).unwrap();
            let pack = Pack::open(&done.idx).unwrap().unwrap();
            match pack.read(&id).unwrap() {
                // K9: a decode that happens to succeed is still caught by the
                // digest check in `read_object`.
                Ok(got) => assert!(got == env || ObjectId::of_serialized(id.alg(), &got) != id),
                Err(e) => assert!(matches!(
                    e,
                    StoreError::CorruptPack {
                        reason: PackError::Inflate,
                        ..
                    }
                )),
            }
            bytes[at] ^= 0x55;
        }
    }

    proptest::proptest! {
        #[test]
        fn deflate_then_inflate_is_identity(
            raw in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..4096),
            repeat in 1usize..8,
        ) {
            let raw = raw.repeat(repeat);
            if let Some(z) = deflate_if_smaller(&raw, Compression::fast()) {
                proptest::prop_assert!(z.len() < raw.len());
                proptest::prop_assert!(codec_bound(z.len() as u64, raw.len() as u64));
                proptest::prop_assert_eq!(inflate_exact(&z, raw.len() as u64), Some(raw));
            }
        }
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
