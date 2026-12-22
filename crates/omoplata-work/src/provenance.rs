//! Conflict-value provenance: the three versions behind a carried value
//! (issue #33, ADR-0011).
//!
//! A carried conflict value in a reconciled queue head renders only two sides:
//! the landed mainline (*onto*, the block's left side) and the incoming change
//! (*mine*, its right side). The common ancestor (*base*) that both edited is
//! not in the file at all, yet it is what a resolver most needs to see what
//! each side changed.
//!
//! Reconciliation knows all three versions at the moment it produces the value,
//! so it records them here, keyed by the value's content (its two sides). The
//! key is content-addressed, which keeps the record findable after the value
//! rides through later reconciliations unchanged, and makes recording
//! idempotent: writing the same value twice writes the same file. A record is
//! metadata, not repository state — losing one only means `omo resolve show`
//! cannot print the base for that value.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use omoplata_algebra::{ConflictTerm, FileLine, FileTerm};
use omoplata_store::{Blob, Object, Repository};
use serde::{Deserialize, Serialize};

use crate::WorkError;

/// The three labeled versions behind one carried conflict value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictProvenance {
    /// Queue whose reconciliation produced the value.
    pub queue: String,
    /// Tree-relative path of the file carrying the value.
    pub path: String,
    /// Qualified definition containing the value, when known.
    pub definition: Option<String>,
    /// The change whose landing produced the value (the *mine* side).
    pub change: String,
    /// The definition as it was in the common ancestor, when it existed there
    /// and could be located (`None` for an added definition or a value outside
    /// any definition).
    pub base: Option<String>,
    /// The landed mainline's lines (the block's left side).
    pub onto: Vec<String>,
    /// The incoming change's lines (the block's right side).
    pub mine: Vec<String>,
    /// Whether the value itself is stored in the tree, as a conflict object.
    /// Records written before that existed lack the field; for them the only
    /// copy of the value is marker text in a blob ([`LegacyValues`]).
    #[serde(default)]
    pub in_tree: bool,
}

/// The content key of a value with these two sides: the hex object id of a
/// blob holding both sides, separated so `(["a"], ["b"])` and `(["a\nb"], [])`
/// differ.
#[must_use]
pub fn value_key(left: &[String], right: &[String]) -> String {
    let mut bytes = Vec::new();
    for line in left {
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    bytes.push(0);
    for line in right {
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    Object::Blob(Blob::new(bytes)).id().hex()
}

/// The directory holding provenance records: `.omoplata/conflicts/`.
#[must_use]
pub fn provenance_dir(repo: &Repository) -> PathBuf {
    repo.control_dir().join("conflicts")
}

fn record_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

/// Persist `record` under its content key (crash-atomic, idempotent).
///
/// An existing record of a value held as marker text is kept: it is what
/// identifies that value in the old trees that still hold it.
///
/// # Errors
///
/// [`WorkError::Io`] if the directory or file cannot be written, and
/// [`WorkError::Decode`] if the record cannot be serialized.
pub fn save_provenance(repo: &Repository, record: &ConflictProvenance) -> Result<(), WorkError> {
    let dir = provenance_dir(repo);
    std::fs::create_dir_all(&dir).map_err(|source| WorkError::Io {
        path: dir.clone(),
        source,
    })?;
    let path = record_path(&dir, &value_key(&record.onto, &record.mine));
    if record.in_tree
        && load_provenance(repo, &record.onto, &record.mine).is_some_and(|old| !old.in_tree)
    {
        return Ok(());
    }
    let json = serde_json::to_vec_pretty(record).map_err(|e| WorkError::Decode(e.to_string()))?;
    omoplata_store::atomic_write(&path, &json).map_err(|e| WorkError::Io {
        path: path.clone(),
        source: std::io::Error::other(e.to_string()),
    })
}

/// Look up the provenance of the value whose sides are `left` / `right`.
///
/// Returns `None` when no record exists (for example, a value that was
/// produced before provenance was recorded, or by a hand edit) or when the
/// record cannot be decoded.
#[must_use]
pub fn load_provenance(
    repo: &Repository,
    left: &[String],
    right: &[String],
) -> Option<ConflictProvenance> {
    let path = record_path(&provenance_dir(repo), &value_key(left, right));
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The conflicts recorded before trees could hold conflict values.
///
/// Their only copy is marker text in a landed file, indistinguishable by
/// itself from a fixture or an example. The provenance record made when
/// reconciliation produced each one tells them apart: marker text is a real
/// conflict exactly when a record names its path and both its sides.
#[derive(Debug, Default)]
pub struct LegacyValues {
    keys_by_path: HashMap<String, HashSet<String>>,
}

impl LegacyValues {
    /// Load the records. Unreadable ones are skipped, as in
    /// [`load_provenance`].
    #[must_use]
    pub fn load(repo: &Repository) -> Self {
        let mut keys_by_path: HashMap<String, HashSet<String>> = HashMap::new();
        let entries = std::fs::read_dir(provenance_dir(repo))
            .into_iter()
            .flatten();
        for entry in entries.flatten() {
            let record = std::fs::read(entry.path())
                .ok()
                .and_then(|bytes| serde_json::from_slice::<ConflictProvenance>(&bytes).ok());
            if let Some(r) = record.filter(|r| !r.in_tree) {
                let key = value_key(&r.onto, &r.mine);
                keys_by_path.entry(r.path).or_default().insert(key);
            }
        }
        Self { keys_by_path }
    }

    /// Whether some record names `path`.
    #[must_use]
    pub fn names(&self, path: &str) -> bool {
        self.keys_by_path.contains_key(path)
    }

    /// The paths some record names.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.keys_by_path.keys().map(String::as_str)
    }

    /// Turn the recorded conflicts in `path`'s marker text into values. Every
    /// other file, and all other marker text, is returned as it is.
    #[must_use]
    pub fn lift(&self, path: &str, file: FileTerm) -> FileTerm {
        let Some(keys) = self.keys_by_path.get(path) else {
            return file;
        };
        if file.is_conflicted() {
            return file;
        }
        let text = file.render();
        let lines: Vec<&str> = text.split('\n').collect();
        let mut out = Vec::with_capacity(lines.len());
        let mut at = 0;
        while let Some(line) = lines.get(at) {
            if let Some((value, len)) = legacy_block(&lines[at..], keys) {
                out.push(FileLine::Conflict(Box::new(value)));
                at += len;
            } else {
                out.push(FileLine::Text((*line).to_owned()));
                at += 1;
            }
        }
        FileTerm::from_lines(out)
    }
}

/// The recorded conflict whose marker block starts `lines`, and the number of
/// lines it spans.
fn legacy_block(lines: &[&str], keys: &HashSet<String>) -> Option<(ConflictTerm, usize)> {
    let start = lines.first()?;
    if !start.trim_start().starts_with("<<<<<<<") {
        return None;
    }
    let sep = lines.iter().position(|l| l.trim_start() == "=======")?;
    let end = lines
        .iter()
        .position(|l| l.trim_start().starts_with(">>>>>>>"))
        .filter(|end| *end > sep)?;
    let side = |range: std::ops::Range<usize>| -> Vec<String> {
        lines[range].iter().map(|l| (*l).to_owned()).collect()
    };
    let (left, right) = (side(1..sep), side(sep + 1..end));
    if !keys.contains(&value_key(&left, &right)) {
        return None;
    }
    // The old rendering left a definition's indentation on the start marker.
    let indent = &start[..start.len() - start.trim_start().len()];
    let lift = |mut side: Vec<String>| -> Vec<FileLine> {
        if let Some(first) = side.first_mut() {
            first.insert_str(0, indent);
        }
        side.into_iter().map(FileLine::Text).collect()
    };
    let value = ConflictTerm {
        base: None,
        left: lift(left),
        right: lift(right),
    };
    Some((value, end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &[&str]) -> Vec<String> {
        s.iter().map(|l| (*l).to_owned()).collect()
    }

    #[test]
    fn key_separates_sides() {
        assert_ne!(
            value_key(&lines(&["a"]), &lines(&["b"])),
            value_key(&lines(&["a", "b"]), &[])
        );
        assert_eq!(
            value_key(&lines(&["a"]), &lines(&["b"])),
            value_key(&lines(&["a"]), &lines(&["b"]))
        );
    }

    #[test]
    fn save_then_load_round_trips_and_misses_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let rec = ConflictProvenance {
            queue: "trunk".into(),
            path: "lib.rs".into(),
            definition: Some("greeting".into()),
            change: "ws/w2".into(),
            base: Some("fn greeting() {}".into()),
            onto: lines(&["fn greeting() { 1 }"]),
            in_tree: true,
            mine: lines(&["fn greeting() { 2 }"]),
        };
        save_provenance(&repo, &rec).unwrap();
        // Idempotent.
        save_provenance(&repo, &rec).unwrap();
        assert_eq!(
            load_provenance(&repo, &rec.onto, &rec.mine),
            Some(rec.clone())
        );
        assert_eq!(load_provenance(&repo, &rec.mine, &rec.onto), None);
    }
}
