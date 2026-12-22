//! The persisted, human-readable git ↔ omoplata id map (issue #32).
//!
//! Import computes a `git oid → omoplata id` mapping for every blob and tree,
//! and every commit maps to the omoplata id of its root tree (an omoplata
//! commit *is* its snapshot tree). Before this module the mapping lived only in
//! memory, so nothing could answer "what is the omo id of git commit
//! `93915b1`?" after the import process exited.
//!
//! [`GitMap`] stores it as plain text at `.omoplata/git/map`, one entry per
//! line, sorted by git oid:
//!
//! ```text
//! <40-hex git oid> <blob|tree|commit> <omoplata id>
//! ```
//!
//! The file is written with [`omoplata_store::atomic_write`], so a reader never
//! sees it torn. Re-imports and git bridge runs merge into it; an entry is never
//! silently rewritten to a different id (see [`GitMap::insert`]).

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use omoplata_store::{ObjectId, Repository};

use crate::error::GitError;
use crate::import::GitImport;
use crate::object::GitOid;

/// What kind of git object a [`GitMap`] entry describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MapKind {
    /// A git blob, mapped to the omoplata blob with the same bytes.
    Blob,
    /// A git tree, mapped to the omoplata tree with the same entries.
    Tree,
    /// A git commit, mapped to the omoplata id of its root tree.
    Commit,
}

impl MapKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
        }
    }
}

impl fmt::Display for MapKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MapKind {
    type Err = GitError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "blob" => Ok(Self::Blob),
            "tree" => Ok(Self::Tree),
            "commit" => Ok(Self::Commit),
            _ => Err(GitError::Decode("git map: unknown entry kind")),
        }
    }
}

/// One [`GitMap`] entry: the kind of the git object and its omoplata id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry {
    /// The git object's kind.
    pub kind: MapKind,
    /// The omoplata id it corresponds to.
    pub omo: ObjectId,
}

/// The git ↔ omoplata id map, persisted at `.omoplata/git/map`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitMap {
    entries: BTreeMap<GitOid, MapEntry>,
}

impl GitMap {
    /// The map file inside a repository: `.omoplata/git/map`.
    #[must_use]
    pub fn path_in(repo: &Repository) -> PathBuf {
        repo.control_dir().join("git").join("map")
    }

    /// Load the map at `path`; a missing file is an empty map.
    ///
    /// # Errors
    /// [`GitError::Io`] if the file cannot be read, or a decode error if a line
    /// is malformed.
    pub fn load(path: &Path) -> Result<Self, GitError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(GitError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let mut map = Self::default();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let mut parts = line.split_whitespace();
            let (Some(git), Some(kind), Some(omo), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(GitError::Decode(
                    "git map: expected `<oid> <kind> <omo-id>`",
                ));
            };
            let omo = omo
                .parse::<ObjectId>()
                .map_err(|_| GitError::Decode("git map: malformed omoplata id"))?;
            map.entries.insert(
                GitOid::from_hex(git)?,
                MapEntry {
                    kind: kind.parse()?,
                    omo,
                },
            );
        }
        Ok(map)
    }

    /// Write the map to `path` atomically, creating the parent directory.
    ///
    /// # Errors
    /// [`GitError::Io`] or a store error if the file cannot be written.
    pub fn save(&self, path: &Path) -> Result<(), GitError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| GitError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut out = String::with_capacity(self.entries.len() * 120);
        for (git, entry) in &self.entries {
            // Writing to a String cannot fail.
            let _ = writeln!(out, "{} {} {}", git.hex(), entry.kind, entry.omo);
        }
        omoplata_store::atomic_write(path, out.as_bytes())?;
        Ok(())
    }

    /// Record `git → (kind, omo)`.
    ///
    /// Git ids are content addresses and so are omoplata ids, so one git oid
    /// can only ever correspond to one omoplata id. An insert that disagrees
    /// with an existing entry is refused rather than silently replacing it.
    /// ([`record_import`](Self::record_import) has the one exception.)
    ///
    /// # Errors
    /// [`GitError::Decode`] if `git` is already mapped to a different id.
    pub fn insert(&mut self, git: GitOid, kind: MapKind, omo: ObjectId) -> Result<(), GitError> {
        match self.entries.get(&git) {
            Some(existing) if existing.omo != omo || existing.kind != kind => Err(
                GitError::Decode("git map: a git oid cannot map to two omoplata ids"),
            ),
            Some(_) => Ok(()),
            None => {
                self.entries.insert(git, MapEntry { kind, omo });
                Ok(())
            }
        }
    }

    /// Merge every blob, tree and commit of `import` into the map.
    ///
    /// A blob keeps its id forever. A tree or commit imported before ADR-0031
    /// maps to an omoplata tree that lost its executable bits and symlinks, so
    /// importing it again replaces the id.
    ///
    /// # Errors
    /// [`GitError::Decode`] if a blob is already mapped to a different id, or an
    /// oid to a different kind.
    pub fn record_import(&mut self, import: &GitImport) -> Result<(), GitError> {
        for (git, omo) in &import.oid_map {
            if let Some(crate::object::GitObject::Tree(_)) = import.git_objects.get(git) {
                self.replace(*git, MapKind::Tree, omo.clone())?;
            } else {
                self.insert(*git, MapKind::Blob, omo.clone())?;
            }
        }
        for commit in import.commit_dag.keys() {
            if let Some(omo) = import.omo_id_of_commit(*commit) {
                self.replace(*commit, MapKind::Commit, omo.clone())?;
            }
        }
        Ok(())
    }

    fn replace(&mut self, git: GitOid, kind: MapKind, omo: ObjectId) -> Result<(), GitError> {
        if self.entries.get(&git).is_some_and(|e| e.kind == kind) {
            self.entries.insert(git, MapEntry { kind, omo });
            return Ok(());
        }
        self.insert(git, kind, omo)
    }

    /// Look up a git oid.
    #[must_use]
    pub fn get(&self, git: &GitOid) -> Option<&MapEntry> {
        self.entries.get(git)
    }

    /// Look up a git oid by a hex prefix of at least 4 characters. Returns the
    /// single match, or `None` when nothing or more than one entry matches.
    #[must_use]
    pub fn get_by_prefix(&self, prefix: &str) -> Option<(GitOid, &MapEntry)> {
        let prefix = prefix.to_ascii_lowercase();
        if prefix.len() < 4 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut hits = self
            .entries
            .iter()
            .filter(|(git, _)| git.hex().starts_with(&prefix));
        let first = hits.next()?;
        if hits.next().is_some() {
            return None;
        }
        Some((*first.0, first.1))
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the map is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omoplata_store::{Blob, Object};

    fn omo(bytes: &[u8]) -> ObjectId {
        Object::Blob(Blob::new(bytes.to_vec())).id()
    }

    #[test]
    fn save_load_roundtrip_is_sorted_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("git").join("map");
        let mut map = GitMap::default();
        map.insert(GitOid::from_bytes([2; 20]), MapKind::Commit, omo(b"b"))
            .unwrap();
        map.insert(GitOid::from_bytes([1; 20]), MapKind::Blob, omo(b"a"))
            .unwrap();
        map.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("0101"));
        assert!(lines[0].contains(" blob sha256:"));
        assert!(lines[1].contains(" commit sha256:"));
        assert_eq!(GitMap::load(&path).unwrap(), map);
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(GitMap::load(&dir.path().join("nope")).unwrap().is_empty());
    }

    #[test]
    fn conflicting_insert_is_refused() {
        let mut map = GitMap::default();
        let git = GitOid::from_bytes([3; 20]);
        map.insert(git, MapKind::Blob, omo(b"x")).unwrap();
        map.insert(git, MapKind::Blob, omo(b"x")).unwrap();
        assert!(map.insert(git, MapKind::Blob, omo(b"y")).is_err());
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn prefix_lookup_requires_a_unique_match() {
        let mut map = GitMap::default();
        map.insert(GitOid::from_bytes([0xab; 20]), MapKind::Blob, omo(b"1"))
            .unwrap();
        let mut other = [0xab; 20];
        other[19] = 0;
        map.insert(GitOid::from_bytes(other), MapKind::Blob, omo(b"2"))
            .unwrap();
        assert!(map.get_by_prefix("abab").is_none(), "ambiguous");
        assert!(map.get_by_prefix(&"ab".repeat(20)).is_some());
        assert!(map.get_by_prefix("ab").is_none(), "too short");
        assert!(map.get_by_prefix("zzzz").is_none(), "not hex");
    }

    #[test]
    fn malformed_lines_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map");
        std::fs::write(&path, "deadbeef blob\n").unwrap();
        assert!(GitMap::load(&path).is_err());
    }
}
