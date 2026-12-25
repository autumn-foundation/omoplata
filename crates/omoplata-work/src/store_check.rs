//! Looking for damage in the object store (`omo verify`, ADR-0036).

use std::collections::HashSet;

use omoplata_store::{Object, ObjectId, Repository, StoreError};

use crate::error::WorkError;
use crate::gc::roots;
use crate::landed_ref::PUBLIC_PREFIX;
use crate::oplog::OpLog;
use crate::workspace::WorkspaceRegistry;

/// What [`check_store`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreCheck {
    /// Objects read and hashed.
    pub objects: u64,
    /// One line for each damaged or missing object.
    pub problems: Vec<String>,
}

/// Read every object that `repo` names, directly or through a tree, and check
/// that its bytes hash to its id.
///
/// What a file in the control directory names need not exist (see [`roots`]),
/// with two exceptions: the refs of landed content and of workspaces, and
/// whatever a stored tree lists. Those that are missing are lost content.
///
/// Holds the repository lock, so nothing is collected meanwhile.
///
/// # Errors
/// [`WorkError`] if the control directory cannot be read. Damage to the store
/// itself is not an error but a [`StoreCheck::problems`] line.
pub fn check_store(repo: &Repository) -> Result<StoreCheck, WorkError> {
    let _guard = repo.lock()?;
    let refs = OpLog::load(OpLog::path_in(repo))?.refs_now();
    let workspaces = WorkspaceRegistry::load(WorkspaceRegistry::path_in(repo))?;
    // Each object with who needs it: the ref or tree entry that names it.
    let mut work: Vec<(ObjectId, Option<String>)> =
        roots(repo)?.into_iter().map(|id| (id, None)).collect();
    // The needed ones go last, so they are popped first and a missing one is
    // reported rather than passed over as a root that names nothing.
    for (name, commit) in &refs {
        let kept = name.starts_with(PUBLIC_PREFIX)
            || name.starts_with("reconciled/")
            || workspaces
                .workspaces()
                .iter()
                .any(|w| w.change.as_str() == name);
        if let (true, Ok(id)) = (kept, commit.as_str().parse::<ObjectId>()) {
            work.push((id, Some(name.clone())));
        }
    }

    let mut out = StoreCheck::default();
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut absent: HashSet<ObjectId> = HashSet::new();
    while let Some((id, needed_by)) = work.pop() {
        if !seen.insert(id.clone()) {
            // Passed over as a root, and now a tree turns out to need it.
            if let Some(by) = needed_by.filter(|_| absent.remove(&id)) {
                out.problems.push(missing(&id, &by));
            }
            continue;
        }
        match repo.read_object(&id) {
            Ok(object) => {
                out.objects += 1;
                if let Object::Tree(tree) = object {
                    for entry in tree.entries() {
                        let by = format!("{} in tree {}", entry.name, short(&id));
                        work.push((entry.id.clone(), Some(by)));
                    }
                }
            }
            Err(StoreError::ObjectNotFound(_)) => match needed_by {
                Some(by) => out.problems.push(missing(&id, &by)),
                None => {
                    absent.insert(id);
                }
            },
            Err(e @ StoreError::Io { .. }) => return Err(e.into()),
            // A broken pack index fails every read the same way.
            Err(e) => {
                let line = e.to_string();
                if !out.problems.contains(&line) {
                    out.problems.push(line);
                }
            }
        }
    }
    out.problems.sort();
    Ok(out)
}

fn missing(id: &ObjectId, by: &str) -> String {
    format!("object {} is missing, needed by {by}", short(id))
}

fn short(id: &ObjectId) -> String {
    id.hex().chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_tree, TreeFile, TreeFiles};
    use omoplata_identity::CommitId;
    use omoplata_store::EntryKind;

    /// A repository whose trunk holds `dir/a` and `b`, one loose blob.
    fn landed() -> (tempfile::TempDir, Repository, ObjectId) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let blob = repo.write_blob(b"content".to_vec()).unwrap();
        let mut files = TreeFiles::new();
        for path in ["dir/a", "b"] {
            files.insert(
                path.to_owned(),
                TreeFile {
                    kind: EntryKind::Blob,
                    id: blob.clone(),
                },
            );
        }
        let tree = build_tree(&repo, &files).unwrap();
        OpLog::mutate_locked(&repo, |log| {
            log.set_ref(
                "reconciled/trunk",
                Some(CommitId::new(tree.to_string())),
                None,
            );
            // Names nothing, which is no loss: nobody landed it.
            log.set_ref(
                "mine",
                Some(CommitId::new(format!("sha256:{}", "ab".repeat(32)))),
                None,
            );
            Ok(())
        })
        .unwrap();
        (dir, repo, blob)
    }

    fn file_of(repo: &Repository, id: &ObjectId) -> std::path::PathBuf {
        let hex = id.hex();
        let mut stack = vec![repo.control_dir().join("objects")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if hex.ends_with(&*path.file_name().unwrap().to_string_lossy()) {
                    return path;
                }
            }
        }
        panic!("{id} is not a loose object");
    }

    #[test]
    fn a_healthy_store_passes_and_says_how_much_it_read() {
        let (_d, repo, ..) = landed();
        let check = check_store(&repo).unwrap();
        assert_eq!(check.problems, Vec::<String>::new());
        assert_eq!(check.objects, 3, "two trees and a blob");
    }

    #[test]
    fn altered_bytes_are_found() {
        let (_d, repo, blob) = landed();
        let path = file_of(&repo, &blob);
        let mut bytes = std::fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let check = check_store(&Repository::open(repo.root()).unwrap()).unwrap();
        assert_eq!(check.problems.len(), 1, "{:?}", check.problems);
        assert!(check.problems[0].contains(&blob.hex()));
    }

    #[test]
    fn landed_content_that_is_gone_is_found() {
        let (_d, repo, blob) = landed();
        std::fs::remove_file(file_of(&repo, &blob)).unwrap();
        let check = check_store(&Repository::open(repo.root()).unwrap()).unwrap();
        assert_eq!(check.problems.len(), 1, "{:?}", check.problems);
        assert!(check.problems[0].contains("in tree"), "{check:?}");

        OpLog::mutate_locked(&repo, |log| {
            let gone = CommitId::new(format!("sha256:{}", "cd".repeat(32)));
            log.set_ref("public/trunk/ws/a", Some(gone), None);
            Ok(())
        })
        .unwrap();
        let check = check_store(&repo).unwrap();
        assert_eq!(check.problems.len(), 2, "{:?}", check.problems);
        assert!(
            check
                .problems
                .iter()
                .any(|p| p.contains("public/trunk/ws/a")),
            "{check:?}"
        );
    }
}
