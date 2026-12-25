//! Comparing an omoplata tree with the git tree that should hold the same files
//! (ADR-0036).
//!
//! This is a second opinion on the bridge. It reads both trees in full and does
//! not consult the id map or the reuse rules that decided what was written, so a
//! mistake in those shows up as a difference.

use std::collections::{BTreeMap, HashSet};

use omoplata_store::{EntryKind, Object, ObjectId, Repository, StoreError};

use crate::error::GitError;
use crate::import::{kind_to_mode, mode_to_kind};
use crate::object::{oid, GitObject, GitOid, GitTreeEntry};

/// A running comparison. One value can compare many trees, reading what they
/// share only once.
#[derive(Debug, Default)]
pub struct TreeComparison {
    /// Files and directories compared.
    pub compared: u64,
    /// One line for each path that differs.
    pub differences: Vec<String>,
    same: HashSet<(ObjectId, GitOid)>,
}

impl TreeComparison {
    /// Compare the omoplata tree `omo` in `repo` with the git tree `git`, whose
    /// objects `get` reads.
    ///
    /// A conflict must appear in git as its marker text. A file that omoplata
    /// has as a plain one may have another mode in git, because trees recorded
    /// before ADR-0031 did not say; every other mode must match.
    ///
    /// # Errors
    /// Any error from reading an object that exists. One that does not exist is
    /// a difference.
    pub fn compare(
        &mut self,
        repo: &Repository,
        omo: &ObjectId,
        git: GitOid,
        get: &mut impl FnMut(GitOid) -> Result<Option<GitObject>, GitError>,
    ) -> Result<(), GitError> {
        self.dir(repo, omo, git, "", get).map(|_| ())
    }

    /// Whether the directory at `at` is the same on both sides.
    fn dir(
        &mut self,
        repo: &Repository,
        omo: &ObjectId,
        git: GitOid,
        at: &str,
        get: &mut impl FnMut(GitOid) -> Result<Option<GitObject>, GitError>,
    ) -> Result<bool, GitError> {
        let pair = (omo.clone(), git);
        if self.same.contains(&pair) {
            return Ok(true);
        }
        let (Some(Object::Tree(ours)), Some(GitObject::Tree(theirs))) =
            (read_omo(repo, omo)?, read_git(git, get)?)
        else {
            return Ok(self.differ(at, "is not a directory on both sides"));
        };
        let mut theirs: BTreeMap<&str, &GitTreeEntry> =
            theirs.iter().map(|e| (e.name.as_str(), e)).collect();
        let mut same = true;
        for entry in ours.entries() {
            let path = if at.is_empty() {
                entry.name.clone()
            } else {
                format!("{at}/{}", entry.name)
            };
            self.compared += 1;
            let Some(there) = theirs.remove(entry.name.as_str()) else {
                same = self.differ(&path, "is missing in git");
                continue;
            };
            let kind = mode_to_kind(&there.mode)?;
            let child = GitOid::from_bytes(there.oid);
            if (entry.kind == EntryKind::Tree) != (kind == EntryKind::Tree) {
                same = self.differ(&path, "is a directory on one side only");
                continue;
            }
            if entry.kind == EntryKind::Tree {
                same &= self.dir(repo, &entry.id, child, &path, get)?;
                continue;
            }
            let mode = entry.kind.with_conflicts(false);
            if mode != EntryKind::Blob && mode != kind {
                let what = format!("has mode {} in git, not {}", there.mode, kind_to_mode(mode));
                same = self.differ(&path, &what);
                continue;
            }
            let bytes = match read_omo(repo, &entry.id)? {
                Some(Object::Blob(blob)) => blob.bytes().to_vec(),
                Some(Object::Conflict(term)) => term.render().into_bytes(),
                Some(Object::Tree(_)) | None => {
                    same = self.differ(&path, "has no content in omo");
                    continue;
                }
            };
            match read_git(child, get)? {
                Some(GitObject::Blob(there)) if there == bytes => {}
                Some(GitObject::Blob(_)) => same = self.differ(&path, "has other content in git"),
                _ => same = self.differ(&path, "has no content in git"),
            }
        }
        for name in theirs.into_keys() {
            let path = if at.is_empty() {
                name.to_owned()
            } else {
                format!("{at}/{name}")
            };
            same = self.differ(&path, "is only in git");
        }
        if same {
            self.same.insert(pair);
        }
        Ok(same)
    }

    /// Note a difference. Always `false`: the two sides are not the same.
    fn differ(&mut self, path: &str, what: &str) -> bool {
        let path = if path.is_empty() {
            "the root tree"
        } else {
            path
        };
        self.differences.push(format!("{path} {what}"));
        false
    }
}

fn read_omo(repo: &Repository, id: &ObjectId) -> Result<Option<Object>, GitError> {
    match repo.read_object(id) {
        Ok(object) => Ok(Some(object)),
        Err(StoreError::ObjectNotFound(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn read_git(
    id: GitOid,
    get: &mut impl FnMut(GitOid) -> Result<Option<GitObject>, GitError>,
) -> Result<Option<GitObject>, GitError> {
    let object = get(id)?;
    if let Some(got) = object.as_ref().map(oid).filter(|got| *got != id) {
        return Err(GitError::OidMismatch {
            expected: id.hex(),
            got: got.hex(),
        });
    }
    Ok(object)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::{write_git_tree, GitMap, GitObjectSource, WriteStats};
    use omoplata_store::{Tree, TreeEntry};

    fn entry(name: &str, kind: EntryKind, id: ObjectId) -> TreeEntry {
        TreeEntry {
            name: name.to_owned(),
            kind,
            id,
        }
    }

    fn write_tree(repo: &Repository, entries: Vec<TreeEntry>) -> ObjectId {
        let mut tree = Tree::new();
        for entry in entries {
            tree.insert(entry.name, entry.kind, entry.id).unwrap();
        }
        repo.write_object(&Object::Tree(tree)).unwrap()
    }

    /// `a`, an executable `run` and `dir/b`.
    fn tree(repo: &Repository, a: &str, run: EntryKind, b: &str) -> ObjectId {
        let blob = |text: &str| repo.write_blob(text.as_bytes().to_vec()).unwrap();
        let write = |entries| write_tree(repo, entries);
        let dir = write(vec![entry("b", EntryKind::Blob, blob(b))]);
        write(vec![
            entry("a", EntryKind::Blob, blob(a)),
            entry("dir", EntryKind::Tree, dir),
            entry("run", run, blob("#!")),
        ])
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        repo: Repository,
        src: GitObjectSource,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path().join("omo")).unwrap();
        let src = GitObjectSource::new(&dir.path().join("git"));
        Fixture {
            _dir: dir,
            repo,
            src,
        }
    }

    impl Fixture {
        fn export(&mut self, tree: &ObjectId) -> GitOid {
            let (mut map, mut stats) = (GitMap::default(), WriteStats::default());
            write_git_tree(&self.repo, tree, None, &mut self.src, &mut map, &mut stats).unwrap()
        }

        fn compare(&mut self, omo: &ObjectId, git: GitOid) -> TreeComparison {
            let mut out = TreeComparison::default();
            let src = &mut self.src;
            out.compare(&self.repo, omo, git, &mut |id| src.get(id))
                .unwrap();
            out
        }
    }

    #[test]
    fn an_exported_tree_is_the_same() {
        let mut f = fixture();
        let omo = tree(&f.repo, "one", EntryKind::Executable, "two");
        let git = f.export(&omo);
        let out = f.compare(&omo, git);
        assert_eq!((out.compared, out.differences.len()), (4, 0));
    }

    #[test]
    fn every_kind_of_difference_is_named() {
        let mut f = fixture();
        let exec = EntryKind::Executable;
        let omo = tree(&f.repo, "one", exec, "two");
        for (a, run, b, want) in [
            ("ONE", exec, "two", "a has other content in git"),
            ("one", EntryKind::Blob, "two", "run has mode 100644"),
            ("one", exec, "TWO", "dir/b has other content in git"),
        ] {
            let other = tree(&f.repo, a, run, b);
            let git = f.export(&other);
            let out = f.compare(&omo, git);
            assert_eq!(out.differences.len(), 1, "{:?}", out.differences);
            assert!(out.differences[0].starts_with(want), "{out:?}");
        }
        // A plain file in omo may be one whose mode an old omo did not record.
        let plain = tree(&f.repo, "one", EntryKind::Blob, "two");
        let git = f.export(&omo);
        assert!(f.compare(&plain, git).differences.is_empty());

        let blob = f.repo.write_blob(b"one".to_vec()).unwrap();
        let small = write_tree(&f.repo, vec![entry("a", EntryKind::Blob, blob)]);
        assert_eq!(
            f.compare(&small, git).differences,
            ["dir is only in git", "run is only in git"]
        );
        let git = f.export(&small);
        assert_eq!(
            f.compare(&omo, git).differences,
            ["dir is missing in git", "run is missing in git"]
        );
    }

    #[test]
    fn objects_git_lost_or_altered_do_not_pass() {
        let mut f = fixture();
        let omo = tree(&f.repo, "one", EntryKind::Executable, "two");
        let git = f.export(&omo);
        let mut objects: HashMap<GitOid, GitObject> = HashMap::new();
        let mut stack = vec![git];
        while let Some(id) = stack.pop() {
            let object = f.src.get(id).unwrap().unwrap();
            if let GitObject::Tree(entries) = &object {
                stack.extend(entries.iter().map(|e| GitOid::from_bytes(e.oid)));
            }
            objects.insert(id, object);
        }
        let one = oid(&GitObject::Blob(b"one".to_vec()));
        let run = |objects: &HashMap<GitOid, GitObject>| {
            let mut out = TreeComparison::default();
            out.compare(&f.repo, &omo, git, &mut |id| Ok(objects.get(&id).cloned()))
                .map(|()| out.differences)
        };
        assert_eq!(run(&objects).unwrap(), Vec::<String>::new());
        objects.insert(one, GitObject::Blob(b"other".to_vec()));
        assert!(matches!(run(&objects), Err(GitError::OidMismatch { .. })));
        objects.remove(&one);
        assert_eq!(run(&objects).unwrap(), ["a has no content in git"]);
        objects.clear();
        assert_eq!(
            run(&objects).unwrap(),
            ["the root tree is not a directory on both sides"]
        );
    }
}
