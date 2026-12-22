//! Trees as flat `path -> entry` maps, and their text files as
//! [`FileTerm`]s whose conflicts are values.
//!
//! Merging and gating read trees through here instead of checking them out
//! first: a checkout writes conflicts as marker text, and once they are text
//! nothing can tell them from a file that merely contains markers.

use std::collections::BTreeMap;

use omoplata_algebra::FileTerm;
use omoplata_store::{Blob, EntryKind, Object, ObjectBatch, ObjectId, Repository, Tree};

use crate::provenance::LegacyValues;
use crate::WorkError;

/// A file in a flattened tree: what its entry says it is, and its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFile {
    /// The entry's kind; never [`EntryKind::Tree`].
    pub kind: EntryKind,
    /// The object holding the content.
    pub id: ObjectId,
}

/// Every file in `tree`, keyed by its `/`-separated path.
///
/// # Errors
///
/// [`WorkError::Store`] if an object cannot be read, [`WorkError::Content`] if
/// `tree` or a subtree entry is not a tree.
pub fn flatten(
    repo: &Repository,
    tree: &ObjectId,
) -> Result<BTreeMap<String, TreeFile>, WorkError> {
    let mut out = BTreeMap::new();
    flatten_into(repo, tree, "", &mut out)?;
    Ok(out)
}

fn flatten_into(
    repo: &Repository,
    tree: &ObjectId,
    prefix: &str,
    out: &mut BTreeMap<String, TreeFile>,
) -> Result<(), WorkError> {
    let Object::Tree(t) = repo.read_object(tree)? else {
        return Err(WorkError::Content(format!("{tree} is not a tree object")));
    };
    for entry in t.entries() {
        let path = format!("{prefix}{}", entry.name);
        if entry.kind == EntryKind::Tree {
            flatten_into(repo, &entry.id, &format!("{path}/"), out)?;
        } else {
            out.insert(
                path,
                TreeFile {
                    kind: entry.kind,
                    id: entry.id.clone(),
                },
            );
        }
    }
    Ok(())
}

/// Write the nested tree for a flat map and return its id. The inverse of
/// [`flatten`].
///
/// # Errors
///
/// [`WorkError::Store`] if an object cannot be written, [`WorkError::Content`]
/// if a path is not a valid tree path or is both a file and a directory.
pub fn build(repo: &Repository, files: &BTreeMap<String, TreeFile>) -> Result<ObjectId, WorkError> {
    let mut batch = repo.batch();
    let id = build_into(&mut batch, files)?;
    batch.commit()?;
    Ok(id)
}

fn build_into(
    batch: &mut ObjectBatch<'_>,
    files: &BTreeMap<String, TreeFile>,
) -> Result<ObjectId, WorkError> {
    let mut tree = Tree::new();
    let mut dirs: BTreeMap<&str, BTreeMap<String, TreeFile>> = BTreeMap::new();
    for (path, file) in files {
        match path.split_once('/') {
            Some((dir, rest)) => {
                dirs.entry(dir)
                    .or_default()
                    .insert(rest.to_owned(), file.clone());
            }
            None => {
                let nested = format!("{path}/");
                if files
                    .range(nested.clone()..)
                    .next()
                    .is_some_and(|(p, _)| p.starts_with(&nested))
                {
                    return Err(WorkError::Content(format!(
                        "{path:?} is both a file and a directory"
                    )));
                }
                tree.insert(path.as_str(), file.kind, file.id.clone())
                    .map_err(|e| WorkError::Content(format!("invalid path {path:?}: {e}")))?;
            }
        }
    }
    for (dir, inner) in &dirs {
        let id = build_into(batch, inner)?;
        tree.insert(*dir, EntryKind::Tree, id)
            .map_err(|e| WorkError::Content(format!("invalid directory {dir:?}: {e}")))?;
    }
    Ok(batch.write(&Object::Tree(tree))?)
}

/// The object that stores `term`: a conflict object when it carries conflicts,
/// else a plain blob of its text.
#[must_use]
pub fn term_object(term: FileTerm) -> (EntryKind, Object) {
    if term.is_conflicted() {
        (EntryKind::Conflict, Object::Conflict(term))
    } else {
        (
            EntryKind::Blob,
            Object::Blob(Blob::new(term.render().into_bytes())),
        )
    }
}

/// Read one file as a term, or `None` when it is not UTF-8 text.
///
/// A plain file is text and nothing else, whatever it contains.
///
/// # Errors
///
/// [`WorkError::Store`] if the object cannot be read, [`WorkError::Content`]
/// if it is not what the entry says.
pub fn read_term(repo: &Repository, file: &TreeFile) -> Result<Option<FileTerm>, WorkError> {
    match repo.read_object(&file.id)? {
        Object::Conflict(term) if file.kind == EntryKind::Conflict => Ok(Some(term)),
        Object::Blob(blob) if file.kind == EntryKind::Blob => Ok(std::str::from_utf8(blob.bytes())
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

/// Every text file in `tree`, as terms. Files that are not UTF-8 are left out.
///
/// A tree written before conflicts were stored as values holds them as marker
/// text. Those that omoplata recorded producing are read as the conflicts they
/// are ([`LegacyValues`]); other marker text is text.
///
/// # Errors
///
/// As [`flatten`] and [`read_term`].
pub fn read_terms(
    repo: &Repository,
    tree: &ObjectId,
) -> Result<BTreeMap<String, FileTerm>, WorkError> {
    let legacy = LegacyValues::load(repo);
    let mut out = BTreeMap::new();
    for (path, file) in flatten(repo, tree)? {
        if let Some(term) = read_term(repo, &file)? {
            let term = legacy.lift(&path, term);
            out.insert(path, term);
        }
    }
    Ok(out)
}

/// Write `files` as a tree and return its id.
///
/// # Errors
///
/// As [`build`].
pub fn write_terms(
    repo: &Repository,
    files: &BTreeMap<String, FileTerm>,
) -> Result<ObjectId, WorkError> {
    let mut batch = repo.batch();
    let mut entries = BTreeMap::new();
    for (path, term) in files {
        let (kind, object) = term_object(term.clone());
        let id = batch.write(&object)?;
        entries.insert(path.clone(), TreeFile { kind, id });
    }
    let id = build_into(&mut batch, &entries)?;
    batch.commit()?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::{save_provenance, ConflictProvenance};
    use omoplata_algebra::{ConflictTerm, FileLine};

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
        let flat = flatten(&repo, &tree).unwrap();
        assert_eq!(flat["dir/conflicted.rs"].kind, EntryKind::Conflict);
        assert_eq!(flat["dir/fixture.rs"].kind, EntryKind::Blob);
        assert_eq!(build(&repo, &flat).unwrap(), tree);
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
        assert_eq!(read["lib.rs"].conflicts().count(), 1);
        assert_eq!(read["lib.rs"].render(), LOOKALIKE);
        assert!(!read["fixture.rs"].is_conflicted());
        // A later landing of the same value must not disown the old record.
        record.in_tree = true;
        save_provenance(&repo, &record).unwrap();
        assert!(read_terms(&repo, &tree).unwrap()["lib.rs"].is_conflicted());
    }
}
