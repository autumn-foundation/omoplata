//! A stored tree as a flat `path -> file` map, and back.
//!
//! Merges work path by path, so they read a tree into [`TreeFiles`], decide
//! each path, and write the result with [`build_tree`]. Nothing goes through
//! the filesystem, so file kinds (ADR-0031) and non-UTF-8 content survive on
//! every platform.

use std::collections::BTreeMap;

use omoplata_store::{EntryKind, Object, ObjectBatch, ObjectId, Repository, Tree};

use crate::error::WorkError;

/// One file of a tree: what it is and where its content is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFile {
    /// The entry's kind; never [`EntryKind::Tree`].
    pub kind: EntryKind,
    /// The blob holding the content (a symlink's target).
    pub id: ObjectId,
}

/// Every file of a tree, keyed by its `/`-separated path.
pub type TreeFiles = BTreeMap<String, TreeFile>;

/// Read every file entry of `tree`, recursively. Empty directories are lost.
///
/// # Errors
/// [`WorkError::Store`] if an object cannot be read, or [`WorkError::Content`]
/// if `tree` or one of its subtrees is not a tree object.
pub fn flatten_tree(repo: &Repository, tree: &ObjectId) -> Result<TreeFiles, WorkError> {
    let mut out = TreeFiles::new();
    flatten_into(repo, tree, "", &mut out)?;
    Ok(out)
}

fn flatten_into(
    repo: &Repository,
    tree: &ObjectId,
    prefix: &str,
    out: &mut TreeFiles,
) -> Result<(), WorkError> {
    let Object::Tree(entries) = repo.read_object(tree)? else {
        return Err(WorkError::Content(format!("{tree} is not a tree object")));
    };
    for entry in entries.entries() {
        let path = format!("{prefix}{}", entry.name);
        match entry.kind {
            EntryKind::Tree => flatten_into(repo, &entry.id, &format!("{path}/"), out)?,
            kind => {
                let id = entry.id.clone();
                out.insert(path, TreeFile { kind, id });
            }
        }
    }
    Ok(())
}

/// Write the nested tree for `files` and return its id.
///
/// # Errors
/// [`WorkError::Content`] if a path is not a valid tree path or is both a file
/// and a directory, or [`WorkError::Store`] if an object cannot be written.
pub fn build_tree(repo: &Repository, files: &TreeFiles) -> Result<ObjectId, WorkError> {
    let mut batch = repo.batch();
    let id = build_into(&mut batch, files)?;
    batch.commit()?;
    Ok(id)
}

fn build_into(batch: &mut ObjectBatch<'_>, files: &TreeFiles) -> Result<ObjectId, WorkError> {
    let invalid =
        |name: &str, e| WorkError::Content(format!("invalid tree entry name {name:?}: {e}"));
    let mut tree = Tree::new();
    let mut dirs: BTreeMap<&str, TreeFiles> = BTreeMap::new();
    for (path, file) in files {
        if let Some((dir, rest)) = path.split_once('/') {
            dirs.entry(dir)
                .or_default()
                .insert(rest.to_owned(), file.clone());
        } else {
            tree.insert(path.as_str(), file.kind, file.id.clone())
                .map_err(|e| invalid(path, e))?;
        }
    }
    for (dir, inner) in &dirs {
        if tree.get(dir).is_some() {
            return Err(WorkError::Content(format!(
                "{dir:?} is both a file and a directory"
            )));
        }
        let id = build_into(batch, inner)?;
        tree.insert(*dir, EntryKind::Tree, id)
            .map_err(|e| invalid(dir, e))?;
    }
    Ok(batch.write(&Object::Tree(tree))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(repo: &Repository, kind: EntryKind, content: &[u8]) -> TreeFile {
        let id = repo.write_blob(content.to_vec()).unwrap();
        TreeFile { kind, id }
    }

    #[test]
    fn flatten_and_build_are_inverse_and_keep_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let files: TreeFiles = [
            ("a.rs", file(&repo, EntryKind::Blob, b"a")),
            ("bin/logo.png", file(&repo, EntryKind::Blob, b"\xff\x00")),
            ("bin/run", file(&repo, EntryKind::Executable, b"#!/bin/sh")),
            ("bin/x/link", file(&repo, EntryKind::Symlink, b"../run")),
        ]
        .map(|(path, f)| (path.to_owned(), f))
        .into();
        let id = build_tree(&repo, &files).unwrap();
        assert_eq!(flatten_tree(&repo, &id).unwrap(), files);
        assert_eq!(build_tree(&repo, &files).unwrap(), id);
    }

    #[test]
    fn a_path_cannot_be_a_file_and_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let f = file(&repo, EntryKind::Blob, b"x");
        let files: TreeFiles = ["x", "x/y"].map(|path| (path.to_owned(), f.clone())).into();
        let err = build_tree(&repo, &files).unwrap_err();
        assert!(err.to_string().contains("both a file and a directory"));
    }
}
