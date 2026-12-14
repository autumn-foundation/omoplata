//! `omo gc`: find every object the repository still names and remove the
//! rest (ADR-0029).
//!
//! **Roots are found conservatively.** Rather than list every file that can
//! name an object (the op log, its checkpoint, submissions, queues, conflict
//! records, the git map, bridge state, …) and keep that list in step with
//! every future feature, [`roots`] reads every file in the control directory
//! except the object store itself and takes every run of exactly 64 hex digits
//! (a SHA-256 object id, bare or after `sha256:`) in its contents or its path
//! as a root. A run that happens not to name an object costs nothing; a state
//! file added later is covered without touching this module. The price is
//! that an object kept alive only by such a coincidence is not collected.
//!
//! **Mark** walks trees from the roots ([`mark`], S1 in
//! `verus/omoplata_gc_model.rs`), and **sweep** is
//! [`Repository::collect`](omoplata_store::Repository::collect) (S3, S4). The
//! whole collection runs under the repository lock, so no operation naming an
//! object is recorded between the two.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use omoplata_store::{CollectStats, Object, ObjectId, Repository, StoreError, LOCK_FILE};

use crate::error::WorkError;

/// Hex digits in a SHA-256 object id.
const ID_HEX_LEN: usize = 64;

/// What [`collect_garbage`] found and did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GcReport {
    /// Distinct object ids named by files in the control directory.
    pub roots: usize,
    /// Objects reachable from those roots (and present).
    pub reachable: usize,
    /// Root or tree entry ids with no stored object: not an error, since a
    /// conservative root may name nothing, and gc never makes it worse.
    pub missing: usize,
    /// The sweep.
    pub sweep: CollectStats,
}

/// Every object id named by a file in `repo`'s control directory, outside the
/// object store: in file contents or in file paths.
///
/// # Errors
/// [`WorkError::Io`] if a directory or file cannot be read.
pub fn roots(repo: &Repository) -> Result<HashSet<ObjectId>, WorkError> {
    let control = repo.control_dir();
    let mut out = HashSet::new();
    let mut stack: Vec<PathBuf> = vec![control.clone()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|source| WorkError::Io {
            path: dir.clone(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| WorkError::Io {
                path: dir.clone(),
                source,
            })?;
            let path = entry.path();
            let rel = path.strip_prefix(&control).unwrap_or(&path);
            if rel == Path::new("objects") || rel == Path::new(LOCK_FILE) {
                continue;
            }
            scan_ids(rel.to_string_lossy().as_bytes(), &mut out);
            let kind = entry.file_type().map_err(|source| WorkError::Io {
                path: path.clone(),
                source,
            })?;
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                match std::fs::read(&path) {
                    Ok(bytes) => scan_ids(&bytes, &mut out),
                    // Removed between listing and reading: a temp file.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => return Err(WorkError::Io { path, source }),
                }
            }
        }
    }
    Ok(out)
}

/// Add every maximal run of exactly [`ID_HEX_LEN`] lowercase hex digits in
/// `bytes` to `out` as a SHA-256 object id.
pub fn scan_ids(bytes: &[u8], out: &mut HashSet<ObjectId>) {
    let is_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let mut i = 0;
    while i < bytes.len() {
        if !is_hex(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_hex(bytes[i]) {
            i += 1;
        }
        if i - start == ID_HEX_LEN {
            if let Ok(hex) = std::str::from_utf8(&bytes[start..i]) {
                if let Ok(id) = format!("sha256:{hex}").parse::<ObjectId>() {
                    out.insert(id);
                }
            }
        }
    }
}

/// Every stored object reachable from `roots` through tree entries (S1).
/// Returns the reachable set and how many named ids were not stored.
///
/// # Errors
/// [`WorkError::Store`] if a stored object cannot be read or fails its
/// integrity check: collecting around a corrupt object could delete what it
/// names, so the collection stops instead.
pub fn mark(
    repo: &Repository,
    roots: impl IntoIterator<Item = ObjectId>,
) -> Result<(HashSet<ObjectId>, usize), WorkError> {
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut missing = 0usize;
    let mut work: Vec<ObjectId> = Vec::new();
    for r in roots {
        if seen.insert(r.clone()) {
            work.push(r);
        }
    }
    let mut live = HashSet::new();
    while let Some(id) = work.pop() {
        let object = match repo.read_object(&id) {
            Ok(o) => o,
            Err(StoreError::ObjectNotFound(_)) => {
                missing += 1;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        live.insert(id);
        if let Object::Tree(tree) = object {
            for entry in tree.entries() {
                if seen.insert(entry.id.clone()) {
                    work.push(entry.id.clone());
                }
            }
        }
    }
    Ok((live, missing))
}

/// Mark from [`roots`] and sweep everything else older than `grace`, holding
/// the repository lock throughout. With `dry_run` nothing is removed.
///
/// # Errors
/// [`WorkError::Store`] if the lock cannot be taken or the store cannot be
/// read or rewritten, [`WorkError::Io`] if a control file cannot be read.
pub fn collect_garbage(
    repo: &Repository,
    grace: Duration,
    dry_run: bool,
) -> Result<GcReport, WorkError> {
    let _guard = repo.lock()?;
    let roots = roots(repo)?;
    let root_count = roots.len();
    let (live, missing) = mark(repo, roots)?;
    let sweep = repo.collect(&live, grace, dry_run)?;
    Ok(GcReport {
        roots: root_count,
        reachable: live.len(),
        missing,
        sweep,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use omoplata_store::{Blob, EntryKind, Tree};

    #[test]
    fn scan_takes_exact_64_hex_runs_only() {
        let a = "a".repeat(64);
        let b = "0123456789abcdef".repeat(4);
        let text = format!(
            "x sha256:{a} {b}\n{}\n{}\nsha256:{}",
            "c".repeat(63),
            "d".repeat(65),
            "E".repeat(64)
        );
        let mut out = HashSet::new();
        scan_ids(text.as_bytes(), &mut out);
        let mut got: Vec<String> = out.iter().map(ObjectId::hex).collect();
        got.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn mark_follows_trees_and_counts_missing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let leaf = repo.write_blob(b"leaf".to_vec()).unwrap();
        let mut inner = Tree::new();
        inner
            .insert("leaf.txt", EntryKind::Blob, leaf.clone())
            .unwrap();
        let inner_id = repo.write_object(&Object::Tree(inner)).unwrap();
        let mut top = Tree::new();
        top.insert("dir", EntryKind::Tree, inner_id.clone())
            .unwrap();
        let top_id = repo.write_object(&Object::Tree(top)).unwrap();
        let loose = repo.write_blob(b"unnamed".to_vec()).unwrap();
        let ghost = Object::Blob(Blob::new(b"never stored".to_vec())).id();

        let (live, missing) = mark(&repo, [top_id.clone(), ghost]).unwrap();
        assert_eq!(missing, 1);
        assert!(live.contains(&top_id) && live.contains(&inner_id) && live.contains(&leaf));
        assert!(!live.contains(&loose));
    }

    #[test]
    fn roots_come_from_control_files_not_objects() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let named = repo.write_blob(b"named".to_vec()).unwrap();
        let unnamed = repo.write_blob(b"unnamed".to_vec()).unwrap();
        let sub = repo.control_dir().join("submissions");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("s.json"), format!("{{\"tip\":\"{named}\"}}")).unwrap();
        // An id in a file *name* counts too.
        let by_name = repo.write_blob(b"by name".to_vec()).unwrap();
        std::fs::write(sub.join(by_name.hex()), b"").unwrap();

        let r = roots(&repo).unwrap();
        assert!(r.contains(&named) && r.contains(&by_name));
        assert!(!r.contains(&unnamed));

        let report = collect_garbage(&repo, Duration::ZERO, false).unwrap();
        assert_eq!(report.sweep.removed, 1);
        assert!(repo.has_object(&named) && repo.has_object(&by_name));
        assert!(!repo.has_object(&unnamed));
    }
}
