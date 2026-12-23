//! A stored tree as a flat `path -> file` map, and back, and its text files as
//! [`FileTerm`]s whose conflicts are values (ADR-0032).
//!
//! Merges work path by path, so they read a tree into [`TreeFiles`], decide
//! each path, and write the result with [`build_tree`]. Nothing goes through
//! the filesystem, so file kinds (ADR-0031) and non-UTF-8 content survive on
//! every platform. Conflicts depend on it too: a checkout writes them as marker
//! text, and once they are text nothing can tell them from a file that merely
//! contains markers.

use std::collections::BTreeMap;

use omoplata_algebra::FileTerm;
use omoplata_store::{Blob, EntryKind, Object, ObjectBatch, ObjectId, Repository, Tree};

use crate::error::WorkError;
use crate::provenance::LegacyValues;

/// One file of a tree: what it is and where its content is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFile {
    /// The entry's kind; never [`EntryKind::Tree`].
    pub kind: EntryKind,
    /// The object holding the content: a blob (for a symlink, its target), or a
    /// conflict object.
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

/// [`flatten_tree`], with the conflicts of trees written before ADR-0032 as
/// conflict objects too.
///
/// Such a tree holds them as marker text. Those that omoplata recorded
/// producing are stored as the conflicts they are ([`LegacyValues`]); other
/// marker text is text.
///
/// # Errors
/// As [`flatten_tree`] and [`read_term`], or [`WorkError::Store`] if an object
/// cannot be written.
pub fn flatten_values(repo: &Repository, tree: &ObjectId) -> Result<TreeFiles, WorkError> {
    let mut files = flatten_tree(repo, tree)?;
    let legacy = LegacyValues::load(repo);
    for path in legacy.paths() {
        let Some(file) = files.get_mut(path).filter(|f| !f.kind.is_conflicted()) else {
            continue;
        };
        let term = read_term(repo, file)?.map(|term| legacy.lift(path, term));
        if let Some(term) = term.filter(FileTerm::is_conflicted) {
            let (kind, object) = term_object(file.kind, term);
            let id = repo.write_object(&object)?;
            *file = TreeFile { kind, id };
        }
    }
    Ok(files)
}

/// The entry and object that store `term` as a file of `kind`: a conflict
/// object when it carries conflicts, else a plain blob of its text. The
/// executable bit is `kind`'s.
#[must_use]
pub fn term_object(kind: EntryKind, term: FileTerm) -> (EntryKind, Object) {
    let kind = kind.with_conflicts(term.is_conflicted());
    let object = if term.is_conflicted() {
        Object::Conflict(term)
    } else {
        Object::Blob(Blob::new(term.render().into_bytes()))
    };
    (kind, object)
}

/// Read one file as a term, or `None` for a symlink or a file that is not UTF-8
/// text.
///
/// A plain file is text and nothing else, whatever it contains.
///
/// # Errors
/// [`WorkError::Store`] if the object cannot be read, [`WorkError::Content`]
/// if it is not what the entry says.
pub fn read_term(repo: &Repository, file: &TreeFile) -> Result<Option<FileTerm>, WorkError> {
    if !file.kind.is_regular_file() {
        return Ok(None);
    }
    match repo.read_object(&file.id)? {
        Object::Conflict(term) if file.kind.is_conflicted() => Ok(Some(term)),
        Object::Blob(blob) if !file.kind.is_conflicted() => Ok(std::str::from_utf8(blob.bytes())
            .ok()
            .map(FileTerm::from_text)),
        other => Err(WorkError::Content(format!(
            "entry says {} but {} is a {:?}",
            file.kind.as_str(),
            file.id,
            other.kind()
        ))),
    }
}

/// Every text file in `tree`, as terms, reading old conflicts as
/// [`flatten_values`] does but writing nothing. Symlinks and files that are not
/// UTF-8 are left out.
///
/// # Errors
/// As [`flatten_tree`] and [`read_term`].
pub fn read_terms(
    repo: &Repository,
    tree: &ObjectId,
) -> Result<BTreeMap<String, FileTerm>, WorkError> {
    let legacy = LegacyValues::load(repo);
    let mut out = BTreeMap::new();
    for (path, file) in flatten_tree(repo, tree)? {
        if let Some(term) = read_term(repo, &file)? {
            let term = legacy.lift(&path, term);
            out.insert(path, term);
        }
    }
    Ok(out)
}

/// Write `files` as a tree of plain (not executable) files.
#[cfg(test)]
pub(crate) fn write_terms(
    repo: &Repository,
    files: &BTreeMap<String, FileTerm>,
) -> Result<ObjectId, WorkError> {
    let mut entries = TreeFiles::new();
    for (path, term) in files {
        let (kind, object) = term_object(EntryKind::Blob, term.clone());
        let id = repo.write_object(&object)?;
        entries.insert(path.clone(), TreeFile { kind, id });
    }
    build_tree(repo, &entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::{save_provenance, ConflictProvenance};
    use omoplata_algebra::{ConflictTerm, FileLine};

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

    const LOOKALIKE: &str = "x\n<<<<<<< left\na\n=======\nb\n>>>>>>> right\ny\n";

    fn store() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        (dir, repo)
    }

    fn term() -> FileTerm {
        let text = |s: &str| vec![FileLine::Text(s.to_owned())];
        FileTerm::from_lines(vec![FileLine::Conflict(Box::new(ConflictTerm {
            base: Some(text("o")),
            left: text("a"),
            right: text("b"),
        }))])
    }

    #[test]
    fn terms_round_trip_through_a_tree() {
        let (_d, repo) = store();
        let files: BTreeMap<String, FileTerm> = [
            ("dir/conflicted.rs".to_owned(), term()),
            ("dir/fixture.rs".to_owned(), FileTerm::from_text(LOOKALIKE)),
            ("plain.txt".to_owned(), FileTerm::from_text("hello\n")),
        ]
        .into();
        let tree = write_terms(&repo, &files).unwrap();
        assert_eq!(read_terms(&repo, &tree).unwrap(), files);
        let flat = flatten_tree(&repo, &tree).unwrap();
        assert_eq!(flat["dir/conflicted.rs"].kind, EntryKind::Conflict);
        assert_eq!(flat["dir/fixture.rs"].kind, EntryKind::Blob);
        assert_eq!(build_tree(&repo, &flat).unwrap(), tree);
    }

    #[test]
    fn an_entry_that_misnames_its_object_is_refused() {
        let (_d, repo) = store();
        let id = repo.write_blob(LOOKALIKE.as_bytes().to_vec()).unwrap();
        let kind = EntryKind::Conflict;
        assert!(read_term(&repo, &TreeFile { kind, id }).is_err());
    }

    #[test]
    fn old_marker_text_is_a_conflict_only_where_one_was_recorded() {
        let (_d, repo) = store();
        let files: BTreeMap<String, FileTerm> = [
            ("lib.rs".to_owned(), FileTerm::from_text(LOOKALIKE)),
            ("fixture.rs".to_owned(), FileTerm::from_text(LOOKALIKE)),
        ]
        .into();
        let tree = write_terms(&repo, &files).unwrap();
        let mut record = ConflictProvenance {
            queue: "trunk".into(),
            path: "lib.rs".into(),
            definition: None,
            change: "ws/a".into(),
            base: None,
            onto: vec!["a".into()],
            mine: vec!["b".into()],
            in_tree: true,
        };
        // Recorded by a version that stores values in the tree: the text is
        // not one of them.
        save_provenance(&repo, &record).unwrap();
        assert!(!read_terms(&repo, &tree).unwrap()["lib.rs"].is_conflicted());

        let (_d, repo) = store();
        let tree = write_terms(&repo, &files).unwrap();
        record.in_tree = false;
        save_provenance(&repo, &record).unwrap();
        let read = read_terms(&repo, &tree).unwrap();
        let stored = flatten_values(&repo, &tree).unwrap();
        assert_eq!(stored["lib.rs"].kind, EntryKind::Conflict);
        assert_eq!(stored["fixture.rs"].kind, EntryKind::Blob);
        assert_eq!(
            read_term(&repo, &stored["lib.rs"]).unwrap().as_ref(),
            Some(&read["lib.rs"])
        );
        assert_eq!(read["lib.rs"].conflicts().count(), 1);
        assert_eq!(read["lib.rs"].render(), LOOKALIKE);
        assert!(!read["fixture.rs"].is_conflicted());
        // A later landing of the same value must not disown the old record.
        record.in_tree = true;
        save_provenance(&repo, &record).unwrap();
        assert!(read_terms(&repo, &tree).unwrap()["lib.rs"].is_conflicted());
    }
}
