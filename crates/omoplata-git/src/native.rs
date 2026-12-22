//! Writing omo-native work into a git repository (issue #34).
//!
//! Exact-mode export ([`crate::export_repo`]) can only echo the git objects an
//! import brought in. This module is the other half: it turns an omoplata tree
//! that never existed in git (for example the reconciled trunk after a landing)
//! into git blobs, trees and a commit, written as loose objects into a real git
//! directory, and moves a branch to it with a compare-and-swap.
//!
//! ## Modes and reuse
//! An omoplata tree records only blob-or-tree per entry, so it cannot say
//! whether a file was executable or a symlink. Conversion therefore takes a
//! **base** git tree (the parent commit's tree): a path that exists in the base
//! keeps the base's mode, and a subtree whose omoplata id equals the base
//! subtree's mapped id is reused by git oid without being rewritten. New paths
//! get mode `100644`. For an unchanged subtree the output is the original git
//! tree, bit for bit.
//!
//! ## Branch updates
//! [`update_branch`] only moves a branch from the value the caller expects, and
//! refuses to move the branch checked out in a non-bare repository, where it
//! would leave git's index and working tree out of step (git's own
//! `receive.denyCurrentBranch` rule).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use omoplata_store::{EntryKind, Object, ObjectId, Repository};

use crate::error::GitError;
use crate::loose::{loose_path, read_loose, write_loose};
use crate::map::{GitMap, MapKind};
use crate::object::{oid, GitCommit, GitObject, GitOid, GitTreeEntry};
use crate::pack::read_all_packs;

/// Reads git objects from a git directory: loose objects on demand, packed
/// objects decoded once on the first miss.
#[derive(Debug)]
pub struct GitObjectSource {
    git_dir: PathBuf,
    packed: Option<HashMap<GitOid, GitObject>>,
}

impl GitObjectSource {
    /// A reader over the git directory `git_dir`.
    #[must_use]
    pub fn new(git_dir: &Path) -> Self {
        Self {
            git_dir: git_dir.to_path_buf(),
            packed: None,
        }
    }

    /// The objects directory, `<git-dir>/objects`.
    #[must_use]
    pub fn objects_dir(&self) -> PathBuf {
        self.git_dir.join("objects")
    }

    /// Whether `oid` is present, loose or packed.
    ///
    /// # Errors
    /// Propagates pack decoding errors.
    pub fn contains(&mut self, oid: GitOid) -> Result<bool, GitError> {
        Ok(self.get(oid)?.is_some())
    }

    /// Read `oid`, or `None` if the repository does not have it.
    ///
    /// # Errors
    /// Propagates loose-object or pack decoding errors.
    pub fn get(&mut self, oid: GitOid) -> Result<Option<GitObject>, GitError> {
        let path = loose_path(&self.objects_dir(), &oid);
        if path.is_file() {
            return read_loose(&path).map(|(_, object)| Some(object));
        }
        if self.packed.is_none() {
            self.packed = Some(read_all_packs(&self.git_dir)?.into_iter().collect());
        }
        Ok(self.packed.as_ref().and_then(|p| p.get(&oid)).cloned())
    }
}

/// Whether `ancestor` is `descendant` or one of its ancestors in `src`'s
/// repository. Walks parent links; a parent the repository does not have (a
/// shallow boundary) ends that path.
///
/// # Errors
/// Propagates object read errors.
pub fn is_ancestor(
    src: &mut GitObjectSource,
    ancestor: GitOid,
    descendant: GitOid,
) -> Result<bool, GitError> {
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![descendant];
    while let Some(oid) = stack.pop() {
        if oid == ancestor {
            return Ok(true);
        }
        if !seen.insert(oid) {
            continue;
        }
        if let Some(GitObject::Commit(commit)) = src.get(oid)? {
            stack.extend(commit.parents.iter().copied());
        }
    }
    Ok(false)
}

/// The root tree of commit `commit` in `src`'s repository, if it is a commit.
///
/// # Errors
/// Propagates object read errors.
pub fn commit_tree(src: &mut GitObjectSource, commit: GitOid) -> Result<Option<GitOid>, GitError> {
    Ok(match src.get(commit)? {
        Some(GitObject::Commit(c)) => Some(c.tree),
        _ => None,
    })
}

/// Who and when, for a commit's `author` and `committer` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    /// `Name <email>`.
    pub ident: String,
    /// Seconds since the Unix epoch.
    pub when: i64,
    /// Timezone offset as git writes it, e.g. `+0000`.
    pub tz: String,
}

impl Signature {
    fn line(&self) -> String {
        format!("{} {} {}", self.ident, self.when, self.tz)
    }
}

/// Counts of what a conversion wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteStats {
    /// Loose objects newly written.
    pub written: usize,
    /// Subtrees and blobs reused from the base tree without rewriting.
    pub reused: usize,
}

/// Convert the omoplata tree `tree` into a git tree inside `src`'s repository,
/// returning its git oid.
///
/// `base` is the git tree to inherit modes and unchanged subtrees from (the
/// parent commit's tree), if any. Every git object written is recorded in
/// `map`, so later runs can reuse it.
///
/// # Errors
/// [`GitError::Store`] if an omoplata object cannot be read, or an I/O or
/// decode error from the git side.
pub fn write_git_tree(
    repo: &Repository,
    tree: &ObjectId,
    base: Option<GitOid>,
    src: &mut GitObjectSource,
    map: &mut GitMap,
    stats: &mut WriteStats,
) -> Result<GitOid, GitError> {
    let bases: Vec<GitOid> = base.into_iter().collect();
    write_git_tree_from(repo, tree, &bases, None, src, map, stats)
}

/// [`write_git_tree`] for a commit with several parents (a merge, ADR-0014).
///
/// `bases` are the parents' git trees, first parent first, and `mode_base` is
/// the merge base's git tree, if known. An omoplata tree records no modes, so
/// modes are merged three-way here: a path takes the mode of the first parent
/// whose mode differs from the merge base's (so a parent that changed only an
/// executable bit keeps that change), else the first parent's that has it.
/// Blobs and subtrees are reused from whichever parent already holds exactly
/// that omoplata content. With `mode_base` given, a parent's subtree is
/// reused whole only when every parent has that same git subtree, since
/// content-equal subtrees can still differ in modes.
///
/// Git has no conflict values, so a conflicted file is written as its working
/// copy text, marker blocks included. Neither that blob nor any tree above it
/// enters `map`: read back from git they are plain text, and the map promises
/// that a git object and its omoplata object are the same content.
///
/// # Errors
/// As [`write_git_tree`].
pub fn write_git_tree_from(
    repo: &Repository,
    tree: &ObjectId,
    bases: &[GitOid],
    mode_base: Option<GitOid>,
    src: &mut GitObjectSource,
    map: &mut GitMap,
    stats: &mut WriteStats,
) -> Result<GitOid, GitError> {
    write_tree(repo, tree, bases, mode_base, src, map, stats).map(|(git, _)| git)
}

/// [`write_git_tree_from`], also saying whether the tree is exactly
/// representable in git (it holds no conflict).
fn write_tree(
    repo: &Repository,
    tree: &ObjectId,
    bases: &[GitOid],
    mode_base: Option<GitOid>,
    src: &mut GitObjectSource,
    map: &mut GitMap,
    stats: &mut WriteStats,
) -> Result<(GitOid, bool), GitError> {
    let merging = mode_base.is_some() && bases.len() > 1;
    // Fast path: a base tree is already this exact omoplata tree (and, when
    // merging modes, every parent agrees on it bit for bit).
    let all_same = bases.windows(2).all(|w| w[0] == w[1]);
    if !merging || all_same {
        if let Some(&reuse) = bases
            .iter()
            .find(|b| map.get(b).is_some_and(|e| &e.omo == tree))
        {
            stats.reused += 1;
            return Ok((reuse, true));
        }
    }
    let Object::Tree(omo_tree) = repo.read_object(tree)? else {
        return Err(GitError::Decode("expected an omoplata tree"));
    };
    let entries_of = |src: &mut GitObjectSource,
                      oid: GitOid|
     -> Result<HashMap<String, GitTreeEntry>, GitError> {
        Ok(match src.get(oid)? {
            Some(GitObject::Tree(entries)) => {
                entries.into_iter().map(|e| (e.name.clone(), e)).collect()
            }
            _ => HashMap::new(),
        })
    };
    // One name -> entry table per base, in parent order.
    let mut base_entries: Vec<HashMap<String, GitTreeEntry>> = Vec::with_capacity(bases.len());
    for base_oid in bases {
        base_entries.push(entries_of(src, *base_oid)?);
    }
    let ancestor = match mode_base {
        Some(oid) => entries_of(src, oid)?,
        None => HashMap::new(),
    };

    let mut exact = true;
    let mut entries = Vec::with_capacity(omo_tree.entries().len());
    for entry in omo_tree.entries() {
        let priors: Vec<&GitTreeEntry> = base_entries
            .iter()
            .filter_map(|b| b.get(&entry.name))
            .collect();
        let before = ancestor.get(&entry.name);
        let (mode, child) = match entry.kind {
            EntryKind::Tree => {
                let subs: Vec<GitOid> = priors
                    .iter()
                    .filter(|p| is_tree_mode(&p.mode))
                    .map(|p| GitOid::from_bytes(p.oid))
                    .collect();
                let sub_base = mode_base.map(|_| {
                    before
                        .filter(|b| is_tree_mode(&b.mode))
                        .map_or(EMPTY_TREE, |b| GitOid::from_bytes(b.oid))
                });
                let (child, child_exact) =
                    write_tree(repo, &entry.id, &subs, sub_base, src, map, stats)?;
                exact &= child_exact;
                ("40000".to_owned(), child)
            }
            EntryKind::Blob | EntryKind::Conflict => {
                exact &= entry.kind == EntryKind::Blob;
                let blobs: Vec<&&GitTreeEntry> =
                    priors.iter().filter(|p| !is_tree_mode(&p.mode)).collect();
                let reuse = blobs
                    .iter()
                    .find(|p| {
                        map.get(&GitOid::from_bytes(p.oid))
                            .is_some_and(|e| e.omo == entry.id)
                    })
                    .copied();
                let base_mode = before
                    .filter(|b| !is_tree_mode(&b.mode))
                    .map(|b| b.mode.as_str());
                let changed_mode = blobs
                    .iter()
                    .find(|p| merging && base_mode.is_some_and(|m| m != p.mode))
                    .copied();
                // A parent that changed the mode wins; else the mode of the
                // base whose content is reused, else the first parent that
                // has the path, else a regular file.
                let mode = changed_mode
                    .or(reuse)
                    .or_else(|| blobs.first().copied())
                    .map_or_else(|| "100644".to_owned(), |p| p.mode.clone());
                let child = if let Some(p) = reuse {
                    stats.reused += 1;
                    GitOid::from_bytes(p.oid)
                } else {
                    write_git_blob(repo, &entry.id, src, map, stats)?
                };
                (mode, child)
            }
        };
        entries.push(GitTreeEntry {
            mode,
            name: entry.name.clone(),
            oid: *child.as_bytes(),
        });
    }
    // Git orders tree entries by name, comparing a subtree as if its name
    // ended in `/`.
    entries.sort_by_key(git_sort_key);
    let object = GitObject::Tree(entries);
    let git = write_if_absent(src, &object, stats)?;
    if exact {
        map.insert(git, MapKind::Tree, tree.clone())?;
    }
    Ok((git, exact))
}

/// The id of git's empty tree: the merge base of a directory that did not
/// exist there.
const EMPTY_TREE: GitOid = GitOid::from_bytes([
    0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6, 0x92, 0x88,
    0xfb, 0xee, 0x49, 0x04,
]);

fn write_git_blob(
    repo: &Repository,
    id: &ObjectId,
    src: &mut GitObjectSource,
    map: &mut GitMap,
    stats: &mut WriteStats,
) -> Result<GitOid, GitError> {
    let blob = match repo.read_object(id)? {
        Object::Blob(blob) => blob,
        Object::Conflict(term) => {
            let text = GitObject::Blob(term.render().into_bytes());
            return write_if_absent(src, &text, stats);
        }
        Object::Tree(_) => return Err(GitError::Decode("expected an omoplata blob")),
    };
    let object = GitObject::Blob(blob.bytes().to_vec());
    let git = write_if_absent(src, &object, stats)?;
    map.insert(git, MapKind::Blob, id.clone())?;
    Ok(git)
}

/// Write `object` as a loose object unless the repository already has it.
fn write_if_absent(
    src: &mut GitObjectSource,
    object: &GitObject,
    stats: &mut WriteStats,
) -> Result<GitOid, GitError> {
    let git = oid(object);
    if !src.contains(git)? {
        write_loose(&src.objects_dir(), object)?;
        stats.written += 1;
    }
    Ok(git)
}

fn is_tree_mode(mode: &str) -> bool {
    mode == "40000" || mode == "040000"
}

fn git_sort_key(entry: &GitTreeEntry) -> Vec<u8> {
    let mut key = entry.name.as_bytes().to_vec();
    if is_tree_mode(&entry.mode) {
        key.push(b'/');
    }
    key
}

/// Write a git commit object for `tree` with `parents` into `src`'s repository.
///
/// # Errors
/// An I/O or encoding error from writing the loose object.
pub fn write_git_commit(
    src: &mut GitObjectSource,
    tree: GitOid,
    parents: &[GitOid],
    author: &Signature,
    committer: &Signature,
    message: &str,
) -> Result<GitOid, GitError> {
    // Writing to a String cannot fail.
    let mut body = format!("tree {}\n", tree.hex());
    for parent in parents {
        let _ = writeln!(body, "parent {}", parent.hex());
    }
    let _ = writeln!(body, "author {}", author.line());
    let _ = writeln!(body, "committer {}", committer.line());
    body.push('\n');
    body.push_str(message);
    if !message.ends_with('\n') {
        body.push('\n');
    }
    let commit = GitCommit::parse(body.as_bytes())?;
    let mut stats = WriteStats::default();
    write_if_absent(src, &GitObject::Commit(commit), &mut stats)
}

/// Move the branch `branch` (e.g. `refs/heads/omo/trunk`) in `git_dir` to
/// `new`, but only if it currently points at `expected` (`None`: the branch
/// must not exist yet).
///
/// # Errors
/// [`GitError::RefMoved`] if the branch is not at `expected`;
/// [`GitError::CheckedOutBranch`] if `branch` is checked out in the worktree
/// of a non-bare repository; [`GitError::Io`] on a write failure.
pub fn update_branch(
    git_dir: &Path,
    branch: &str,
    expected: Option<GitOid>,
    new: GitOid,
) -> Result<(), GitError> {
    check_branch_writable(git_dir, branch)?;
    let current = crate::refs::read_refs(git_dir)?
        .into_iter()
        .find(|(name, _)| name == branch)
        .map(|(_, oid)| oid);
    if current != expected {
        return Err(GitError::RefMoved {
            name: branch.to_owned(),
            expected: expected.map_or_else(|| "(absent)".to_owned(), |o| o.hex()),
            found: current.map_or_else(|| "(absent)".to_owned(), |o| o.hex()),
        });
    }
    let mut path = git_dir.to_path_buf();
    for comp in branch.split('/') {
        path.push(comp);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| GitError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    omoplata_store::atomic_write(&path, format!("{}\n", new.hex()).as_bytes())?;
    Ok(())
}

/// Check, before writing anything, that `branch` is a branch the bridge may
/// move: under `refs/heads/`, and not the branch checked out in a worktree.
///
/// # Errors
/// [`GitError::BadRef`] or [`GitError::CheckedOutBranch`].
pub fn check_branch_writable(git_dir: &Path, branch: &str) -> Result<(), GitError> {
    if !branch.starts_with("refs/heads/") || branch.contains("..") {
        return Err(GitError::BadRef {
            name: branch.to_owned(),
            reason: "bridge branches must be under refs/heads/",
        });
    }
    if checked_out_branch(git_dir).as_deref() == Some(branch) && is_non_bare(git_dir) {
        return Err(GitError::CheckedOutBranch(branch.to_owned()));
    }
    Ok(())
}

/// The branch `HEAD` names symbolically, if any.
#[must_use]
pub fn checked_out_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref:")
        .map(|target| target.trim().to_owned())
}

/// Whether `git_dir` belongs to a worktree (it is named `.git`, or its config
/// says `bare = false`).
fn is_non_bare(git_dir: &Path) -> bool {
    if git_dir.file_name().is_some_and(|n| n == ".git") {
        return true;
    }
    std::fs::read_to_string(git_dir.join("config")).is_ok_and(|config| {
        config
            .lines()
            .map(|l| l.split_whitespace().collect::<String>())
            .any(|l| l == "bare=false")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use omoplata_store::{Blob, Tree};

    fn repo_with_tree(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Repository, ObjectId) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path().join("omo")).unwrap();
        let mut tree = Tree::new();
        for (name, bytes) in files {
            let id = repo
                .write_object(&Object::Blob(Blob::new(bytes.to_vec())))
                .unwrap();
            tree.insert(*name, EntryKind::Blob, id).unwrap();
        }
        let id = repo.write_object(&Object::Tree(tree)).unwrap();
        (dir, repo, id)
    }

    #[test]
    fn new_tree_gets_regular_modes_and_git_order() {
        let (dir, repo, tree) = repo_with_tree(&[("b.txt", b"b"), ("a.txt", b"a")]);
        let git_dir = dir.path().join("git");
        std::fs::create_dir_all(git_dir.join("objects")).unwrap();
        let mut src = GitObjectSource::new(&git_dir);
        let mut map = GitMap::default();
        let mut stats = WriteStats::default();
        let git = write_git_tree(&repo, &tree, None, &mut src, &mut map, &mut stats).unwrap();
        let Some(GitObject::Tree(entries)) = src.get(git).unwrap() else {
            panic!("tree not written");
        };
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "b.txt"]);
        assert!(entries.iter().all(|e| e.mode == "100644"));
        assert_eq!(stats.written, 3);
        assert_eq!(map.get(&git).unwrap().omo, tree);
    }

    #[test]
    fn merge_tree_takes_modes_and_reuse_from_either_parent() {
        // omo tree: a.txt (from the first parent) and run.sh (added by the
        // second parent as an executable).
        let (dir, repo, tree) = repo_with_tree(&[("a.txt", b"a"), ("run.sh", b"#!/bin/sh\n")]);
        let git_dir = dir.path().join("git");
        std::fs::create_dir_all(git_dir.join("objects")).unwrap();
        let mut src = GitObjectSource::new(&git_dir);
        let mut map = GitMap::default();
        let mut stats = WriteStats::default();
        let mut blob = |bytes: &[u8]| {
            let git =
                write_if_absent(&mut src, &GitObject::Blob(bytes.to_vec()), &mut stats).unwrap();
            let omo = repo.write_blob(bytes.to_vec()).unwrap();
            map.insert(git, MapKind::Blob, omo).unwrap();
            git
        };
        let a = blob(b"a");
        let run = blob(b"#!/bin/sh\n");
        let entry = |mode: &str, name: &str, oid: GitOid| GitTreeEntry {
            mode: mode.into(),
            name: name.into(),
            oid: *oid.as_bytes(),
        };
        let first = write_if_absent(
            &mut src,
            &GitObject::Tree(vec![entry("100644", "a.txt", a)]),
            &mut stats,
        )
        .unwrap();
        let second = write_if_absent(
            &mut src,
            &GitObject::Tree(vec![
                entry("100644", "a.txt", a),
                entry("100755", "run.sh", run),
            ]),
            &mut stats,
        )
        .unwrap();
        let mut stats = WriteStats::default();
        let git = write_git_tree_from(
            &repo,
            &tree,
            &[first, second],
            None,
            &mut src,
            &mut map,
            &mut stats,
        )
        .unwrap();
        let Some(GitObject::Tree(entries)) = src.get(git).unwrap() else {
            panic!("tree not written");
        };
        let run_entry = entries.iter().find(|e| e.name == "run.sh").unwrap();
        assert_eq!(run_entry.mode, "100755", "the second parent's mode is kept");
        assert_eq!(stats.reused, 2, "both blobs are reused from the parents");
        // Single-parent conversion of the same tree loses nothing it had.
        let mut stats = WriteStats::default();
        let one =
            write_git_tree(&repo, &tree, Some(first), &mut src, &mut map, &mut stats).unwrap();
        let Some(GitObject::Tree(entries)) = src.get(one).unwrap() else {
            panic!("tree not written");
        };
        assert!(entries.iter().all(|e| e.mode == "100644"));
    }

    #[test]
    fn merge_tree_keeps_a_mode_only_change_from_either_parent() {
        // Content is identical everywhere; only the second parent made
        // `run.sh` executable. The omo tree cannot tell, the merge base can.
        let (dir, repo, tree) = repo_with_tree(&[("run.sh", b"#!/bin/sh\n")]);
        let git_dir = dir.path().join("git");
        std::fs::create_dir_all(git_dir.join("objects")).unwrap();
        let mut src = GitObjectSource::new(&git_dir);
        let mut map = GitMap::default();
        let mut stats = WriteStats::default();
        let run = write_if_absent(
            &mut src,
            &GitObject::Blob(b"#!/bin/sh\n".to_vec()),
            &mut stats,
        )
        .unwrap();
        map.insert(
            run,
            MapKind::Blob,
            repo.write_blob(b"#!/bin/sh\n".to_vec()).unwrap(),
        )
        .unwrap();
        let mut git_tree = |mode: &str| {
            let t = GitObject::Tree(vec![GitTreeEntry {
                mode: mode.into(),
                name: "run.sh".into(),
                oid: *run.as_bytes(),
            }]);
            let oid = write_if_absent(&mut src, &t, &mut stats).unwrap();
            map.insert(oid, MapKind::Tree, tree.clone()).unwrap();
            oid
        };
        let plain = git_tree("100644");
        let exec = git_tree("100755");
        let mode_of = |src: &mut GitObjectSource, oid: GitOid| match src.get(oid).unwrap() {
            Some(GitObject::Tree(e)) => e[0].mode.clone(),
            _ => panic!("not a tree"),
        };
        for parents in [[plain, exec], [exec, plain]] {
            let mut stats = WriteStats::default();
            let git = write_git_tree_from(
                &repo,
                &tree,
                &parents,
                Some(plain),
                &mut src,
                &mut map,
                &mut stats,
            )
            .unwrap();
            assert_eq!(mode_of(&mut src, git), "100755", "parents {parents:?}");
        }
        // Without a merge base the first parent's mode is all there is.
        let mut stats = WriteStats::default();
        let git = write_git_tree_from(
            &repo,
            &tree,
            &[plain, exec],
            None,
            &mut src,
            &mut map,
            &mut stats,
        )
        .unwrap();
        assert_eq!(mode_of(&mut src, git), "100644");
    }

    #[test]
    fn sort_key_puts_trees_after_same_prefix_files() {
        let file = GitTreeEntry {
            mode: "100644".into(),
            name: "a.b".into(),
            oid: [0; 20],
        };
        let dir = GitTreeEntry {
            mode: "40000".into(),
            name: "a".into(),
            oid: [0; 20],
        };
        // git orders `a.b` before the tree `a` (compared as `a/`).
        assert!(git_sort_key(&file) < git_sort_key(&dir));
    }

    #[test]
    fn update_branch_is_compare_and_swap() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join("bare.git");
        std::fs::create_dir_all(git_dir.join("refs").join("heads")).unwrap();
        std::fs::create_dir_all(git_dir.join("objects")).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let a = GitOid::from_bytes([1; 20]);
        let b = GitOid::from_bytes([2; 20]);
        update_branch(&git_dir, "refs/heads/omo/trunk", None, a).unwrap();
        assert!(matches!(
            update_branch(&git_dir, "refs/heads/omo/trunk", None, b),
            Err(GitError::RefMoved { .. })
        ));
        update_branch(&git_dir, "refs/heads/omo/trunk", Some(a), b).unwrap();
        assert!(matches!(
            update_branch(&git_dir, "HEAD", Some(b), a),
            Err(GitError::BadRef { .. })
        ));
    }

    #[test]
    fn checked_out_branch_of_a_worktree_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(git_dir.join("refs").join("heads")).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(matches!(
            update_branch(
                &git_dir,
                "refs/heads/main",
                None,
                GitOid::from_bytes([1; 20])
            ),
            Err(GitError::CheckedOutBranch(_))
        ));
    }
}
