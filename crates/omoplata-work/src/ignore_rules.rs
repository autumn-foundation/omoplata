//! **Ignore rules** — which entries of a workspace a snapshot records
//! (ADR-0030).
//!
//! A snapshot takes the whole working copy without asking which files to add,
//! so it must leave out what `.gitignore` names. The rule has one exception,
//! the same one git makes: a file the change already tracks stays tracked.
//!
//! Every walk of a workspace (snapshot and checkout) asks a [`Level`] about each
//! entry, so they cannot disagree on what is recorded. The rules U1-U6 are
//! machine-checked in `verus/omoplata_ignore_model.rs`.

use std::fs::{DirEntry, FileType};
use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::Match;
use omoplata_store::{EntryKind, Object, Repository, Tree};

use crate::error::WorkError;

/// The file each directory's patterns are read from.
const IGNORE_FILE: &str = ".gitignore";

/// How a snapshot treats one directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Treatment {
    /// Record the file or symbolic link.
    File,
    /// Walk into the directory.
    Dir,
    /// Leave the entry out of the snapshot, and alone on checkout.
    Withhold,
}

/// One directory of a workspace walk: the patterns in force there and what the
/// change already tracks there.
#[derive(Debug)]
pub(crate) struct Level<'a> {
    parent: Option<&'a Level<'a>>,
    patterns: Gitignore,
    /// Whether this directory, or one above it, is ignored. Git's rule: a
    /// pattern cannot re-include a file whose directory is excluded.
    ignored: bool,
    tracked: Option<Tree>,
}

impl Level<'static> {
    /// The workspace root `dir`, where the change tracks `tracked`. Ignore files
    /// above `dir` are not read, so a snapshot depends only on the workspace.
    pub(crate) fn root(dir: &Path, tracked: Option<Tree>) -> Result<Self, WorkError> {
        Ok(Level {
            parent: None,
            patterns: read_patterns(dir)?,
            ignored: false,
            tracked,
        })
    }
}

impl<'a> Level<'a> {
    /// The subdirectory `name` of this level, at `dir`.
    pub(crate) fn enter<'b>(
        &'b self,
        repo: &Repository,
        name: &str,
        dir: &Path,
    ) -> Result<Level<'b>, WorkError> {
        let tracked = match self.tracked_entry(name) {
            Some((EntryKind::Tree, id)) => match repo.read_object(id)? {
                Object::Tree(tree) => Some(tree),
                Object::Blob(_) | Object::Conflict(_) => {
                    return Err(WorkError::Content(format!(
                        "entry {name} claims tree but stored object is a blob"
                    )))
                }
            },
            _ => None,
        };
        Ok(Level {
            parent: Some(self),
            patterns: read_patterns(dir)?,
            ignored: self.is_ignored(dir, true),
            tracked,
        })
    }

    /// How a snapshot treats `entry`, whose UTF-8 name is `name`.
    pub(crate) fn treatment(&self, name: &str, entry: &DirEntry, file_type: FileType) -> Treatment {
        let is_dir = file_type.is_dir();
        let by_type = by_file_type(file_type);
        if by_type == Treatment::Withhold {
            return by_type;
        }
        let tracked = self
            .tracked_entry(name)
            .is_some_and(|(kind, _)| (kind == EntryKind::Tree) == is_dir);
        if tracked || !self.is_ignored(&entry.path(), is_dir) {
            by_type
        } else {
            Treatment::Withhold
        }
    }

    /// Whether the snapshot of this directory should be dropped from its
    /// parent: nothing in it was recorded, but only because entries were
    /// `withheld`. Git trees never hold such a directory, so recording it would
    /// make a clean checkout look edited. A genuinely empty directory is kept,
    /// and so is one the change tracks as empty.
    pub(crate) fn drops(&self, snapshot: &Tree, withheld: bool) -> bool {
        let tracked_empty = self.tracked.as_ref().is_some_and(is_empty);
        is_empty(snapshot) && (withheld || self.ignored) && !tracked_empty
    }

    /// The entry the change already tracks as `name`.
    pub(crate) fn tracked_entry(
        &self,
        name: &str,
    ) -> Option<(EntryKind, &omoplata_store::ObjectId)> {
        let entry = self.tracked.as_ref()?.get(name)?;
        Some((entry.kind, &entry.id))
    }

    /// Whether `path`, an entry of this directory, is ignored. The deepest
    /// ignore file with a matching pattern decides.
    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if self.ignored {
            return true;
        }
        let mut level = Some(self);
        while let Some(l) = level {
            match l.patterns.matched(path, is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => level = l.parent,
            }
        }
        false
    }
}

/// How an entry is treated when no rule excludes it. A symbolic link is recorded
/// itself, never what it points at. Sockets and devices have no object kind, so
/// they are withheld.
pub(crate) fn by_file_type(file_type: FileType) -> Treatment {
    if file_type.is_dir() {
        Treatment::Dir
    } else if file_type.is_file() || file_type.is_symlink() {
        Treatment::File
    } else {
        Treatment::Withhold
    }
}

fn is_empty(tree: &Tree) -> bool {
    tree.entries().is_empty()
}

/// The patterns of `dir`'s own ignore file; none if it has no regular one (git
/// does not follow a symlinked `.gitignore` either). A pattern that cannot be
/// parsed is skipped, as git does.
fn read_patterns(dir: &Path) -> Result<Gitignore, WorkError> {
    let path = dir.join(IGNORE_FILE);
    let io = |source| WorkError::Io {
        path: path.clone(),
        source,
    };
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(Gitignore::empty()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Gitignore::empty()),
        Err(source) => return Err(io(source)),
    }
    let bytes = std::fs::read(&path).map_err(io)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut builder = GitignoreBuilder::new(dir);
    for line in text.trim_start_matches('\u{feff}').lines() {
        let _ = builder.add_line(None, line);
    }
    builder
        .build()
        .map_err(|e| WorkError::Content(format!("cannot use {}: {e}", path.display())))
}
