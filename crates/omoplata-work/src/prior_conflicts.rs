//! Reading conflicts back from text that was written out as marker blocks.
//!
//! A checkout and the git bridge both write a conflict as a marker block
//! (ADR-0032). When that text comes back, only the tree it was written from can
//! say which marker blocks are conflicts. [`PriorConflicts`] holds that tree's
//! conflicts and applies the same rules to both.

use std::collections::HashMap;

use omoplata_algebra::FileTerm;
use omoplata_store::{Blob, Object, ObjectId, Repository};

use crate::error::WorkError;
use crate::provenance::LegacyValues;
use crate::tree_files::{read_term, TreeFiles};

/// The conflicts of the tree some text was written from.
#[derive(Debug, Default)]
pub struct PriorConflicts {
    /// Every file of that tree, as recorded.
    files: TreeFiles,
    by_path: HashMap<String, FileTerm>,
    /// Conflicted files whose path no longer exists, by the id of the blob that
    /// holds their written form: a new file with that content is one, moved.
    gone: HashMap<ObjectId, FileTerm>,
    legacy: LegacyValues,
}

impl PriorConflicts {
    /// The conflicts of `files`, including those a version older than ADR-0032
    /// stored as marker text. `is_gone` says whether a path is missing from
    /// where the text comes back from.
    ///
    /// # Errors
    ///
    /// As [`read_term`].
    pub fn new(
        repo: &Repository,
        files: TreeFiles,
        is_gone: impl Fn(&str) -> bool,
    ) -> Result<Self, WorkError> {
        let legacy = LegacyValues::load(repo);
        let mut out = Self {
            files,
            ..Self::default()
        };
        for (path, file) in &out.files {
            if !file.kind.is_conflicted() && !legacy.names(path) {
                continue;
            }
            let term = read_term(repo, file)?.map(|term| legacy.lift(path, term));
            let Some(term) = term.filter(FileTerm::is_conflicted) else {
                continue;
            };
            if is_gone(path) {
                let written = Object::Blob(Blob::new(term.render().into_bytes()));
                out.gone.insert(written.id(), term.clone());
            }
            out.by_path.insert(path.clone(), term);
        }
        out.legacy = legacy;
        Ok(out)
    }

    /// The file at `path` as a term if it is, or was, one of these conflicts,
    /// or `None` if it is plain content. `blob` is the id of its content as a
    /// blob, and `text` reads it (`None` when it is not UTF-8).
    ///
    /// * A file unchanged since the prior tree is what it was, whatever it looks
    ///   like. This also keeps a checkout of an older tree from looking edited.
    /// * A file with the content of a conflict whose path is gone is that
    ///   conflict, moved.
    /// * A file at a conflict's path is an edit of it ([`FileTerm::reread`]). A
    ///   version older than ADR-0032 may have written it, always with markers
    ///   of the usual length, so its recorded conflicts are looked for too.
    ///
    /// # Errors
    ///
    /// [`WorkError::HalfResolved`] if the markers no longer form blocks or could
    /// be a conflict that is not recognized, or an error from `text`.
    pub fn recognize(
        &self,
        path: &str,
        blob: &ObjectId,
        text: impl FnOnce() -> Result<Option<String>, WorkError>,
    ) -> Result<Option<FileTerm>, WorkError> {
        if self.files.get(path).is_some_and(|f| &f.id == blob) {
            return Ok(None);
        }
        if let Some(term) = self.gone.get(blob) {
            return Ok(Some(term.clone()));
        }
        let Some(term) = self.by_path.get(path) else {
            return Ok(None);
        };
        let Some(text) = text()? else {
            return Ok(None);
        };
        let half_resolved = || WorkError::HalfResolved {
            path: path.to_owned(),
        };
        let read = term.reread(&text).map_err(|_| half_resolved())?;
        let read = self.legacy.lift(path, read);
        if !read.is_conflicted() && self.legacy.names(path) {
            // An edited conflict from an older version matches no record, and
            // among other text like it no rule can tell its markers apart.
            let own = starts(&term.render()).saturating_sub(term.conflicts().count());
            if starts(&text) > own {
                return Err(half_resolved());
            }
        }
        Ok(Some(read))
    }
}

/// How many lines of `text` look like the start of a marker block.
fn starts(text: &str) -> usize {
    text.lines()
        .filter(|l| l.trim_start().starts_with("<<<<<<<"))
        .count()
}
