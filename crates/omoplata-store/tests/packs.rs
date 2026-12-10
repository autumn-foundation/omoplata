//! Packed object store behaviour (ADR-0024): compatibility with loose-object
//! repositories, repack/unpack, roll-up, concurrent readers, and corruption;
//! compressed entries and version-1 index compatibility (ADR-0027).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use omoplata_store::{Blob, EntryKind, Object, ObjectId, Repository, StoreError, Tree};
use proptest::prelude::*;
use tempfile::tempdir;

fn blob(bytes: &[u8]) -> Object {
    Object::Blob(Blob::new(bytes.to_vec()))
}

fn pack_dir(repo: &Repository) -> PathBuf {
    repo.control_dir().join("objects").join("pack")
}

fn files_with_ext(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == ext))
        .collect();
    out.sort();
    out
}

fn assert_blob(repo: &Repository, id: &ObjectId, bytes: &[u8]) {
    match repo.read_object(id).unwrap() {
        Object::Blob(b) => assert_eq!(b.bytes(), bytes),
        other => panic!("expected blob, got {other:?}"),
    }
    assert!(repo.has_object(id));
}

#[test]
fn batch_commit_writes_one_pack_not_loose_files() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut batch = repo.batch();
    let ids: Vec<_> = (0..100u32)
        .map(|i| batch.write(&blob(&i.to_le_bytes())).unwrap())
        .collect();
    let stats = batch.commit().unwrap();
    assert_eq!(stats.published, 100);
    assert_eq!(files_with_ext(&pack_dir(&repo), "pack").len(), 1);
    assert_eq!(files_with_ext(&pack_dir(&repo), "idx").len(), 1);
    let counts = repo.object_counts().unwrap();
    assert_eq!(counts.loose, 0);
    assert_eq!(counts.packed, 100);
    for (i, id) in ids.iter().enumerate() {
        assert_blob(&repo, id, &(i as u32).to_le_bytes());
    }
}

/// Compatibility: a repository whose objects are all loose files (as every
/// repository before ADR-0024) reads as before, and `repack` migrates it.
#[test]
fn legacy_loose_repository_reads_and_migrates() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let a = repo.write_blob(b"alpha".to_vec()).unwrap();
    let b = repo.write_blob(b"beta".to_vec()).unwrap();
    let mut tree = Tree::new();
    tree.insert("a", EntryKind::Blob, a.clone()).unwrap();
    tree.insert("b", EntryKind::Blob, b.clone()).unwrap();
    let t = repo.write_object(&Object::Tree(tree)).unwrap();
    // A pre-pack repository has no pack directory at all.
    fs::remove_dir_all(pack_dir(&repo)).unwrap();

    let repo = Repository::open(dir.path()).unwrap();
    assert_blob(&repo, &a, b"alpha");
    assert!(matches!(repo.read_object(&t).unwrap(), Object::Tree(_)));
    assert_eq!(repo.object_counts().unwrap().loose, 3);

    let stats = repo.repack().unwrap();
    assert_eq!(stats.written, 3);
    assert_eq!(stats.loose_removed, 3);
    let counts = repo.object_counts().unwrap();
    assert_eq!((counts.loose, counts.packs, counts.packed), (0, 1, 3));
    // Shard directories are kept (a concurrent loose writer may be using one),
    // but hold no object files.
    for shard in fs::read_dir(repo.control_dir().join("objects").join("sha256")).unwrap() {
        assert_eq!(fs::read_dir(shard.unwrap().path()).unwrap().count(), 0);
    }
    let fresh = Repository::open(dir.path()).unwrap();
    assert_blob(&fresh, &a, b"alpha");
    assert_blob(&fresh, &b, b"beta");
    assert!(matches!(fresh.read_object(&t).unwrap(), Object::Tree(_)));
}

#[test]
fn repack_is_idempotent() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    repo.write_blob(b"one".to_vec()).unwrap();
    assert!(repo.repack().unwrap().pack.is_some());
    assert_eq!(
        repo.repack().unwrap(),
        omoplata_store::RepackStats::default()
    );
}

/// Downgrade path: `unpack` turns every packed object back into a loose file,
/// the layout an `omo` from before ADR-0024 reads.
#[test]
fn unpack_restores_the_loose_layout() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut batch = repo.batch();
    let x = batch.write(&blob(b"x")).unwrap();
    let y = batch.write(&blob(b"y")).unwrap();
    batch.commit().unwrap();
    let stats = repo.unpack().unwrap();
    assert_eq!((stats.written, stats.packs_removed), (2, 1));
    assert!(files_with_ext(&pack_dir(&repo), "idx").is_empty());
    for (id, bytes) in [(&x, b"x"), (&y, b"y")] {
        let hex = id.hex();
        let (shard, rest) = hex.split_at(2);
        let loose = repo
            .control_dir()
            .join("objects")
            .join("sha256")
            .join(shard)
            .join(rest);
        assert_eq!(fs::read(loose).unwrap(), blob(bytes).serialize());
    }
    let fresh = Repository::open(dir.path()).unwrap();
    assert_blob(&fresh, &x, b"x");
}

/// Many small batches roll up: the pack count stays bounded and every object
/// stays readable throughout.
#[test]
fn small_batches_roll_up() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut ids = Vec::new();
    for i in 0..40u32 {
        let mut batch = repo.batch();
        ids.push((i, batch.write(&blob(&i.to_be_bytes())).unwrap()));
        batch.commit().unwrap();
        let packs = files_with_ext(&pack_dir(&repo), "idx").len();
        assert!(
            packs <= omoplata_store::ROLL_UP_THRESHOLD + 1,
            "{packs} packs"
        );
    }
    let fresh = Repository::open(dir.path()).unwrap();
    for (i, id) in &ids {
        assert_blob(&fresh, id, &i.to_be_bytes());
    }
    assert_eq!(fresh.object_counts().unwrap().packed, 40);
}

/// K5: a handle whose pack cache predates a repack still finds every object,
/// though the loose files and packs it knew about are gone.
#[test]
fn stale_handle_finds_objects_moved_by_another_handle() {
    let dir = tempdir().unwrap();
    let writer = Repository::init(dir.path()).unwrap();
    let loose = writer.write_blob(b"was loose".to_vec()).unwrap();
    let mut batch = writer.batch();
    let packed = batch.write(&blob(b"was packed")).unwrap();
    batch.commit().unwrap();

    let reader = Repository::open(dir.path()).unwrap();
    assert_blob(&reader, &packed, b"was packed"); // caches the first pack

    let other = Repository::open(dir.path()).unwrap();
    other.repack().unwrap();
    assert_eq!(files_with_ext(&pack_dir(&other), "idx").len(), 1);

    assert_blob(&reader, &loose, b"was loose");
    assert_blob(&reader, &packed, b"was packed");
    let mut batch = other.batch();
    let late = batch.write(&blob(b"published later")).unwrap();
    batch.commit().unwrap();
    assert_blob(&reader, &late, b"published later");
}

#[test]
fn objects_already_packed_are_not_written_again() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut batch = repo.batch();
    let id = batch.write(&blob(b"once")).unwrap();
    batch.commit().unwrap();
    let mut batch = repo.batch();
    assert!(batch.contains(&id).unwrap());
    batch.write(&blob(b"once")).unwrap();
    assert!(batch.is_empty());
    assert_eq!(batch.commit().unwrap().published, 0);
    assert_eq!(repo.write_object(&blob(b"once")).unwrap(), id);
    assert_eq!(repo.object_counts().unwrap().loose, 0);
}

#[test]
fn tampered_pack_bytes_fail_integrity() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut batch = repo.batch();
    let id = batch.write(&blob(b"hello")).unwrap();
    batch.commit().unwrap();
    let pack = files_with_ext(&pack_dir(&repo), "pack").remove(0);
    let mut bytes = fs::read(&pack).unwrap();
    // Flip a payload byte: the object region starts after the 8-byte magic.
    let at = bytes.len() - 32 - 1;
    bytes[at] ^= 0x20;
    fs::write(&pack, &bytes).unwrap();
    let fresh = Repository::open(dir.path()).unwrap();
    assert!(matches!(
        fresh.read_object(&id),
        Err(StoreError::Integrity(_))
    ));
    // A repack refuses to copy a damaged object and removes nothing.
    assert!(matches!(
        fresh.repack(),
        Ok(_) | Err(StoreError::Integrity(_))
    ));
    fresh.write_blob(b"another".to_vec()).unwrap();
    assert!(matches!(fresh.repack(), Err(StoreError::Integrity(_))));
    assert!(pack.exists());
}

#[test]
fn corrupt_index_is_reported_not_ignored() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut batch = repo.batch();
    let id = batch.write(&blob(b"indexed")).unwrap();
    batch.commit().unwrap();
    let idx = files_with_ext(&pack_dir(&repo), "idx").remove(0);
    fs::write(&idx, b"OMOIDX01 garbage").unwrap();
    let fresh = Repository::open(dir.path()).unwrap();
    assert!(matches!(
        fresh.read_object(&id),
        Err(StoreError::CorruptPack { .. })
    ));
    assert!(!fresh.has_object(&id));
}

/// Source-like bytes that deflate well.
fn source_text(n: usize) -> Vec<u8> {
    (0..n)
        .flat_map(|i| format!("pub fn item_{i}() -> u32 {{ {i} }}\n").into_bytes())
        .collect()
}

#[test]
fn batches_store_compressible_objects_deflated() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let texts: Vec<Vec<u8>> = (1..40).map(|k| source_text(k * 10)).collect();
    let mut batch = repo.batch();
    let ids: Vec<_> = texts
        .iter()
        .map(|t| batch.write(&blob(t)).unwrap())
        .collect();
    batch.commit().unwrap();
    let counts = repo.object_counts().unwrap();
    assert_eq!(counts.packed, texts.len());
    assert!(
        counts.packed_bytes * 3 < counts.packed_raw_bytes,
        "{counts:?}"
    );
    let pack = files_with_ext(&pack_dir(&repo), "pack").remove(0);
    assert!(fs::metadata(&pack).unwrap().len() < counts.packed_raw_bytes / 3);
    let fresh = Repository::open(dir.path()).unwrap();
    for (id, t) in ids.iter().zip(&texts) {
        assert_blob(&fresh, id, t);
    }
}

/// Write a pack exactly as ADR-0024 did: envelopes stored as is, behind a
/// version-1 index. Returns the ids written.
fn write_v1_pack(repo: &Repository, payloads: &[Vec<u8>]) -> Vec<ObjectId> {
    use sha2::{Digest as _, Sha256};
    let mut pack = b"OMOPACK1".to_vec();
    let mut entries = Vec::new();
    for p in payloads {
        let o = blob(p);
        let env = o.serialize();
        entries.push((o.id(), pack.len() as u64, env.len() as u64));
        pack.extend_from_slice(&env);
    }
    let sum = Sha256::digest(&pack);
    pack.extend_from_slice(&sum);
    entries.sort_by(|a, b| a.0.digest().cmp(b.0.digest()));
    entries.dedup_by(|a, b| a.0 == b.0);
    let mut idx = b"OMOIDX01".to_vec();
    idx.push(1); // sha256
    idx.push(32);
    idx.extend_from_slice(&[0; 6]);
    idx.extend_from_slice(&(entries.len() as u64).to_be_bytes());
    idx.extend_from_slice(&(pack.len() as u64).to_be_bytes());
    idx.extend_from_slice(&sum);
    for (id, off, len) in &entries {
        idx.extend_from_slice(id.digest());
        idx.extend_from_slice(&off.to_be_bytes());
        idx.extend_from_slice(&len.to_be_bytes());
    }
    let idx_sum = Sha256::digest(&idx);
    idx.extend_from_slice(&idx_sum);
    let hex: String = sum.iter().map(|b| format!("{b:02x}")).collect();
    let dir = pack_dir(repo);
    fs::write(dir.join(format!("pack-{hex}.pack")), &pack).unwrap();
    fs::write(dir.join(format!("pack-{hex}.idx")), &idx).unwrap();
    entries.into_iter().map(|(id, _, _)| id).collect()
}

/// Compatibility: packs written before ADR-0027 (version-1 index, nothing
/// deflated) read as before, and `repack` rewrites them compressed.
#[test]
fn version_one_packs_read_and_repack_compressed() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let texts: Vec<Vec<u8>> = (1..20).map(|k| source_text(k * 20)).collect();
    write_v1_pack(&repo, &texts);
    let repo = Repository::open(dir.path()).unwrap();
    for t in &texts {
        assert_blob(&repo, &blob(t).id(), t);
    }
    let before = repo.object_counts().unwrap();
    assert_eq!(before.packed_bytes, before.packed_raw_bytes);

    repo.repack().unwrap();
    let after = repo.object_counts().unwrap();
    assert_eq!(after.packed, texts.len());
    assert_eq!(after.packed_raw_bytes, before.packed_raw_bytes);
    assert!(after.packed_bytes * 3 < before.packed_bytes, "{after:?}");
    let idx = files_with_ext(&pack_dir(&repo), "idx").remove(0);
    assert_eq!(&fs::read(&idx).unwrap()[..8], b"OMOIDX02");
    let fresh = Repository::open(dir.path()).unwrap();
    for t in &texts {
        assert_blob(&fresh, &blob(t).id(), t);
    }
    // And the downgrade path still writes plain loose files.
    fresh.unpack().unwrap();
    let loose = Repository::open(dir.path()).unwrap();
    assert_eq!(loose.object_counts().unwrap().packs, 0);
    for t in &texts {
        assert_blob(&loose, &blob(t).id(), t);
    }
}

/// Codex P2 on PR 59: a version-1 pack whose bytes do not change when
/// rewritten (nothing deflates) keeps its name, and its index must still be
/// upgraded, or every repack would redo the migration forever.
#[test]
fn version_one_pack_with_nothing_to_deflate_is_upgraded_once() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let ids = write_v1_pack(&repo, &[b"tiny".to_vec()]);
    let repo = Repository::open(dir.path()).unwrap();
    let stats = repo.repack().unwrap();
    assert!(stats.pack.is_some());
    let idx = files_with_ext(&pack_dir(&repo), "idx");
    assert_eq!(idx.len(), 1);
    assert_eq!(&fs::read(&idx[0]).unwrap()[..8], b"OMOIDX02");
    assert_eq!(files_with_ext(&pack_dir(&repo), "pack").len(), 1);
    assert_eq!(repo.repack().unwrap().pack, None, "migration repeated");
    let fresh = Repository::open(dir.path()).unwrap();
    assert_eq!(fresh.repack().unwrap().pack, None);
    assert_blob(&fresh, &ids[0], b"tiny");
}

/// K8/K9: damage inside a deflated entry is an error, never wrong bytes, and
/// a repack refuses to copy it.
#[test]
fn tampered_deflated_entry_fails_and_blocks_repack() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let text = source_text(200);
    let mut batch = repo.batch();
    let id = batch.write(&blob(&text)).unwrap();
    batch.commit().unwrap();
    let pack = files_with_ext(&pack_dir(&repo), "pack").remove(0);
    let mut bytes = fs::read(&pack).unwrap();
    let at = 8 + (bytes.len() - 8 - 32) / 2;
    bytes[at] ^= 0x20;
    fs::write(&pack, &bytes).unwrap();
    let fresh = Repository::open(dir.path()).unwrap();
    assert!(matches!(
        fresh.read_object(&id),
        Err(StoreError::CorruptPack { .. } | StoreError::Integrity(_))
    ));
    fresh.write_blob(b"another".to_vec()).unwrap();
    assert!(matches!(
        fresh.repack(),
        Err(StoreError::CorruptPack { .. } | StoreError::Integrity(_))
    ));
    assert!(pack.exists());
}

/// A crash after the pack was written but before its index was published
/// leaves an unindexed pack and a temp index. Neither is read, and the
/// objects in them are simply absent.
#[test]
fn unpublished_pack_is_invisible() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut batch = repo.batch();
    let id = batch.write(&blob(b"crashed")).unwrap();
    batch.commit().unwrap();
    let idx = files_with_ext(&pack_dir(&repo), "idx").remove(0);
    let tmp = idx.with_file_name(format!(
        ".{}.tmp.1.1",
        idx.file_name().unwrap().to_string_lossy()
    ));
    fs::rename(&idx, &tmp).unwrap();
    let fresh = Repository::open(dir.path()).unwrap();
    assert!(!fresh.has_object(&id));
    assert!(matches!(
        fresh.read_object(&id),
        Err(StoreError::ObjectNotFound(_))
    ));
    // Young leftovers survive a repack: a live writer may own them.
    fresh.repack().unwrap();
    assert!(tmp.exists());
    // Writing the object again publishes it normally.
    let mut batch = fresh.batch();
    batch.write(&blob(b"crashed")).unwrap();
    batch.commit().unwrap();
    assert!(fresh.has_object(&id));
}

#[derive(Debug, Clone)]
enum Op {
    Loose(Vec<u8>),
    Batch(Vec<Vec<u8>>),
    Repack,
    Unpack,
    Reopen,
}

fn op() -> impl Strategy<Value = Op> {
    // Short arbitrary bytes (stored as is) and repeated ones long enough to
    // deflate (ADR-0027), so both entry forms are in every mix.
    let bytes = prop_oneof![
        2 => prop::collection::vec(any::<u8>(), 0..24),
        1 => (prop::collection::vec(any::<u8>(), 1..16), 4usize..64)
            .prop_map(|(b, n)| b.repeat(n)),
    ];
    prop_oneof![
        3 => bytes.clone().prop_map(Op::Loose),
        4 => prop::collection::vec(bytes, 0..6).prop_map(Op::Batch),
        1 => Just(Op::Repack),
        1 => Just(Op::Unpack),
        1 => Just(Op::Reopen),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    /// K4/K6 differential: whatever mix of loose writes, batches, repacks,
    /// unpacks, and reopened handles, the store holds exactly the objects
    /// written so far, each with its bytes; an object is never lost.
    #[test]
    fn store_matches_a_map_under_any_op_sequence(ops in prop::collection::vec(op(), 1..24)) {
        let dir = tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        // A second handle that never rescans on its own initiative.
        let observer = Repository::open(dir.path()).unwrap();
        for op in ops {
            match op {
                Op::Loose(b) => {
                    let id = repo.write_blob(b.clone()).unwrap();
                    model.insert(id.to_string(), b);
                }
                Op::Batch(bs) => {
                    let mut batch = repo.batch();
                    let mut staged = Vec::new();
                    for b in bs {
                        staged.push((batch.write(&blob(&b)).unwrap(), b));
                    }
                    for (id, _) in &staged {
                        if !model.contains_key(&id.to_string()) {
                            prop_assert!(!repo.has_object(id), "staged object visible before commit");
                        }
                    }
                    batch.commit().unwrap();
                    for (id, b) in staged {
                        model.insert(id.to_string(), b);
                    }
                }
                Op::Repack => { repo.repack().unwrap(); }
                Op::Unpack => { repo.unpack().unwrap(); }
                Op::Reopen => { repo = Repository::open(dir.path()).unwrap(); }
            }
            for (id, bytes) in &model {
                let id: ObjectId = id.parse().unwrap();
                for handle in [&repo, &observer] {
                    match handle.read_object(&id) {
                        Ok(Object::Blob(b)) => prop_assert_eq!(b.bytes(), bytes.as_slice()),
                        other => prop_assert!(false, "lost {id}: {other:?}"),
                    }
                }
            }
            let absent = blob(b"never written by this test, longer than 24 bytes");
            prop_assert!(!repo.has_object(&absent.id()));
        }
        let counts = Repository::open(dir.path()).unwrap().object_counts().unwrap();
        prop_assert!(counts.loose + counts.packed >= model.len());
    }
}

/// K5 under real concurrency: one thread keeps moving every object between
/// loose files and packs (repack, unpack, repack, ...) while another reads
/// them all through a handle whose pack cache it never refreshes by hand.
/// No read may miss.
#[test]
fn reads_never_miss_while_another_thread_repacks() {
    let dir = tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut ids = Vec::new();
    for i in 0..64u32 {
        ids.push((i, repo.write_blob(i.to_be_bytes().to_vec()).unwrap()));
    }
    let root = dir.path().to_path_buf();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let churn = {
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            let r = Repository::open(&root).unwrap();
            let mut n = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if n % 2 == 0 {
                    r.repack().unwrap();
                } else {
                    r.unpack().unwrap();
                }
                n += 1;
            }
            n
        })
    };
    let reader = Repository::open(dir.path()).unwrap();
    for _ in 0..60 {
        for (i, id) in &ids {
            match reader.read_object(id) {
                Ok(Object::Blob(b)) => assert_eq!(b.bytes(), i.to_be_bytes()),
                other => panic!("read of {id} missed during churn: {other:?}"),
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let rounds = churn.join().unwrap();
    assert!(rounds > 0);
}
