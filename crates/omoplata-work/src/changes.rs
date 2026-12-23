//! What a workspace changed against its base (ADR-0033): the comparison behind
//! `omo status` and `omo diff`.
//!
//! The working copy is read with [`snapshot_workspace`], so a change reported
//! here is exactly one the next snapshot would record.
//!
//! The rules are modelled and proved in `verus/omoplata_changes_model.rs`
//! (Y1-Y5); the tests below check the shipping code against the same
//! properties.

use std::collections::BTreeSet;
use std::path::Path;

use omoplata_identity::CommitId;
use omoplata_store::{EntryKind, Object, ObjectId, Repository, Tree};

use crate::error::WorkError;
use crate::workspace::snapshot_workspace;

/// One side of a [`FileChange`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    /// What the tree entry is. [`EntryKind::Tree`] only for an empty directory.
    pub kind: EntryKind,
    /// The object holding the content.
    pub id: ObjectId,
}

/// A path whose recorded state differs between two trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// The `/`-separated path from the tree's root; an empty directory's ends
    /// in `/`.
    pub path: String,
    /// The old state, or `None` if the path was added.
    pub old: Option<FileVersion>,
    /// The new state, or `None` if the path was deleted.
    pub new: Option<FileVersion>,
}

/// The result of [`workspace_changes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceChanges {
    /// Every changed path, in path order.
    pub changes: Vec<FileChange>,
    /// Paths of the base that neither the working copy nor the change's `held`
    /// tree has: the workspace never checked them out, so their absence is not
    /// a deletion.
    pub never_held: Vec<String>,
    /// Whether the working copy differs from the change's tip, so that the next
    /// snapshot would record something.
    pub unrecorded: bool,
}

/// Compare the working copy in `dir` with `base`.
///
/// `tip` is the change's last snapshot. `held` is the tree the workspace is
/// known to have had on disk ([`crate::ChangeOrigin::held`]); a base path missing
/// from the working copy counts as deleted only if that tree has it, which is
/// also when landing deletes it (ADR-0034).
///
/// The working copy's objects are written to the store, as a snapshot would;
/// the op log is not touched.
///
/// # Errors
///
/// [`snapshot_workspace`]'s errors, plus [`WorkError::Store`] if a tree cannot
/// be read and [`WorkError::Content`] if a tree's subtree is not one.
pub fn workspace_changes(
    repo: &Repository,
    dir: &Path,
    tip: Option<&CommitId>,
    base: Option<&ObjectId>,
    held: Option<&ObjectId>,
) -> Result<WorkspaceChanges, WorkError> {
    let working = snapshot_workspace(repo, dir, tip)?;
    let tip: Option<ObjectId> = tip.and_then(|t| t.as_str().parse().ok());
    let unrecorded = match &tip {
        Some(tip) => *tip != working,
        None => !root_tree(repo, Some(&working))?.entries().is_empty(),
    };

    let mut changes = diff_trees(repo, base, Some(&working))?;
    let mut never_held = Vec::new();
    if changes.iter().any(|c| c.new.is_none()) {
        let known = tree_paths(repo, held)?;
        changes.retain(|c| {
            let keep = c.new.is_some() || known.contains(&c.path);
            if !keep {
                never_held.push(c.path.clone());
            }
            keep
        });
    }
    Ok(WorkspaceChanges {
        changes,
        never_held,
        unrecorded,
    })
}

/// Every path whose kind or content differs between the trees `old` and `new`,
/// in path order. `None` is the empty tree, as is a change recorded as a single
/// blob, which holds no paths.
///
/// Identical subtrees are skipped without being read.
///
/// # Errors
///
/// [`WorkError::Store`] if a tree cannot be read, or [`WorkError::Content`] if
/// a tree entry's object is not a tree.
pub fn diff_trees(
    repo: &Repository,
    old: Option<&ObjectId>,
    new: Option<&ObjectId>,
) -> Result<Vec<FileChange>, WorkError> {
    let mut out = Vec::new();
    if old != new {
        walk(
            repo,
            "",
            &root_tree(repo, old)?,
            &root_tree(repo, new)?,
            &mut out,
        )?;
        out.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(out)
}

/// Every path in `tree`, as [`diff_trees`] names them.
///
/// # Errors
///
/// As [`diff_trees`].
pub fn tree_paths(
    repo: &Repository,
    tree: Option<&ObjectId>,
) -> Result<BTreeSet<String>, WorkError> {
    Ok(diff_trees(repo, None, tree)?
        .into_iter()
        .map(|c| c.path)
        .collect())
}

fn root_tree(repo: &Repository, id: Option<&ObjectId>) -> Result<Tree, WorkError> {
    match id.map(|id| repo.read_object(id)).transpose()? {
        Some(Object::Tree(tree)) => Ok(tree),
        Some(Object::Blob(_) | Object::Conflict(_)) | None => Ok(Tree::new()),
    }
}

/// One name of a directory level, on one side.
enum Side {
    Absent,
    Leaf(FileVersion),
    Dir(Tree),
}

fn side(repo: &Repository, tree: &Tree, name: &str) -> Result<Side, WorkError> {
    let Some(entry) = tree.get(name) else {
        return Ok(Side::Absent);
    };
    let leaf = FileVersion {
        kind: entry.kind,
        id: entry.id.clone(),
    };
    if entry.kind != EntryKind::Tree {
        return Ok(Side::Leaf(leaf));
    }
    match repo.read_object(&entry.id)? {
        // An empty directory has no file to stand for it, so it is a leaf.
        Object::Tree(sub) if sub.entries().is_empty() => Ok(Side::Leaf(leaf)),
        Object::Tree(sub) => Ok(Side::Dir(sub)),
        Object::Blob(_) | Object::Conflict(_) => Err(WorkError::Content(format!(
            "tree entry {name:?} points at {}, which is not a tree",
            entry.id
        ))),
    }
}

fn walk(
    repo: &Repository,
    prefix: &str,
    old: &Tree,
    new: &Tree,
    out: &mut Vec<FileChange>,
) -> Result<(), WorkError> {
    let names: BTreeSet<&str> = old
        .entries()
        .iter()
        .chain(new.entries())
        .map(|e| e.name.as_str())
        .collect();
    let empty = Tree::new();
    for name in names {
        if old.get(name) == new.get(name) {
            continue;
        }
        let path = format!("{prefix}{name}");
        let (before, after) = (side(repo, old, name)?, side(repo, new, name)?);
        let (old_leaf, old_dir) = split(before, &empty);
        let (new_leaf, new_dir) = split(after, &empty);
        // An empty directory and a file of one name are different paths
        // (`x/` and `x`), so each is reported on its own.
        match (old_leaf, new_leaf) {
            (Some(o), Some(n)) if is_dir(&o) != is_dir(&n) => {
                push(out, &path, Some(o), None);
                push(out, &path, None, Some(n));
            }
            (None, None) => {}
            (o, n) => push(out, &path, o, n),
        }
        walk(repo, &format!("{path}/"), &old_dir, &new_dir, out)?;
    }
    Ok(())
}

fn split(side: Side, empty: &Tree) -> (Option<FileVersion>, Tree) {
    match side {
        Side::Absent => (None, empty.clone()),
        Side::Leaf(leaf) => (Some(leaf), empty.clone()),
        Side::Dir(tree) => (None, tree),
    }
}

fn is_dir(version: &FileVersion) -> bool {
    version.kind == EntryKind::Tree
}

fn push(out: &mut Vec<FileChange>, path: &str, old: Option<FileVersion>, new: Option<FileVersion>) {
    let slash = if old.iter().chain(&new).any(is_dir) {
        "/"
    } else {
        ""
    };
    out.push(FileChange {
        path: format!("{path}{slash}"),
        old,
        new,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::snapshot;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    type Files = BTreeMap<String, String>;

    fn write_all(dir: &Path, files: &Files) {
        for (rel, content) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
    }

    fn tree_of(repo: &Repository, files: &Files) -> ObjectId {
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), files);
        snapshot(repo, dir.path()).unwrap()
    }

    fn files(pairs: &[(&str, &str)]) -> Files {
        pairs
            .iter()
            .map(|(p, c)| ((*p).to_owned(), (*c).to_owned()))
            .collect()
    }

    fn paths(changes: &[FileChange]) -> Vec<&str> {
        changes.iter().map(|c| c.path.as_str()).collect()
    }

    #[test]
    fn an_empty_directory_is_its_own_path() {
        let store = tempfile::tempdir().unwrap();
        let repo = Repository::init(store.path()).unwrap();
        let old = tree_of(&repo, &files(&[("x", "file")]));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("x")).unwrap();
        let new = snapshot(&repo, dir.path()).unwrap();
        let changes = diff_trees(&repo, Some(&old), Some(&new)).unwrap();
        assert_eq!(paths(&changes), ["x", "x/"]);
        assert!(changes[0].new.is_none() && changes[1].old.is_none());
    }

    #[test]
    fn a_directory_that_gains_its_first_file_is_no_longer_empty() {
        let store = tempfile::tempdir().unwrap();
        let repo = Repository::init(store.path()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("x")).unwrap();
        let old = snapshot(&repo, dir.path()).unwrap();
        let new = tree_of(&repo, &files(&[("x/a", "1")]));
        let changes = diff_trees(&repo, Some(&old), Some(&new)).unwrap();
        assert_eq!(paths(&changes), ["x/", "x/a"]);
    }

    #[test]
    fn a_blob_tip_holds_no_paths() {
        let store = tempfile::tempdir().unwrap();
        let repo = Repository::init(store.path()).unwrap();
        let blob = repo.write_blob("text").unwrap();
        let new = tree_of(&repo, &files(&[("a", "1")]));
        let changes = diff_trees(&repo, Some(&blob), Some(&new)).unwrap();
        assert_eq!(paths(&changes), ["a"]);
    }

    fn files_strategy() -> impl Strategy<Value = Files> {
        // Nested under `d/` and `d/e/` so that subtrees are shared, changed and
        // removed; no name is both a file and a directory.
        let path = prop_oneof!["[abc]", "d/[abc]", "d/e/[abc]", "f/[ab]"];
        proptest::collection::btree_map(path, "[xy]", 0..8)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Y1/Y2: exactly the differing paths are reported, each once, with the
        /// right content on each side.
        #[test]
        fn diff_trees_reports_exactly_the_differences(
            old in files_strategy(),
            new in files_strategy(),
        ) {
            let store = tempfile::tempdir().unwrap();
            let repo = Repository::init(store.path()).unwrap();
            let (o, n) = (tree_of(&repo, &old), tree_of(&repo, &new));
            let changes = diff_trees(&repo, Some(&o), Some(&n)).unwrap();
            let text = |v: &Option<FileVersion>| {
                v.as_ref().map(|v| match repo.read_object(&v.id).unwrap() {
                    Object::Blob(b) => String::from_utf8(b.bytes().to_vec()).unwrap(),
                    _ => panic!("only plain files here"),
                })
            };
            let got: Vec<_> = changes
                .iter()
                .map(|c| (c.path.clone(), text(&c.old), text(&c.new)))
                .collect();
            let all: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
            let want: Vec<_> = all
                .into_iter()
                .filter(|p| old.get(*p) != new.get(*p))
                .map(|p| (p.clone(), old.get(p).cloned(), new.get(p).cloned()))
                .collect();
            prop_assert_eq!(got, want);
        }

        /// Y4: a base path missing from the working copy is reported once,
        /// as a deletion exactly when the workspace held it.
        #[test]
        fn a_missing_base_path_is_deleted_only_if_held(
            base in files_strategy(),
            held in files_strategy(),
            working in files_strategy(),
        ) {
            let store = tempfile::tempdir().unwrap();
            let repo = Repository::init(store.path()).unwrap();
            let (b, h) = (tree_of(&repo, &base), tree_of(&repo, &held));
            let dir = tempfile::tempdir().unwrap();
            write_all(dir.path(), &working);
            let got = workspace_changes(&repo, dir.path(), None, Some(&b), Some(&h)).unwrap();
            let deleted: Vec<&String> =
                got.changes.iter().filter(|c| c.new.is_none()).map(|c| &c.path).collect();
            let missing = || base.keys().filter(|p| !working.contains_key(*p));
            prop_assert_eq!(deleted, missing().filter(|p| held.contains_key(*p)).collect::<Vec<_>>());
            prop_assert_eq!(
                got.never_held.iter().collect::<Vec<_>>(),
                missing().filter(|p| !held.contains_key(*p)).collect::<Vec<_>>()
            );
            prop_assert_eq!(got.unrecorded, !working.is_empty());
        }
    }
}
