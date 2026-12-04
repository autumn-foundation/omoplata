//! Shallow-clone boundaries (`<git-dir>/shallow`, issue #30).
//!
//! A shallow clone (`git clone --depth N`, the default in most CI and agent
//! environments) does not contain the parents of its oldest commits. Git lists
//! those boundary commits, one 40-hex oid per line, in `<git-dir>/shallow`, and
//! treats each of them as a root: `git log`, `git rev-list` and `git fsck` stop
//! there instead of reporting the absent parents as corruption.
//!
//! Import follows the same rule. A commit listed in the shallow file is
//! imported **with its parent links intact** (its bytes must still round-trip
//! for I9), but the walk does not follow them. Exporting such an import writes
//! the same `shallow` file back out, so the exported directory is the same
//! shallow repository git started with.

use std::collections::BTreeSet;
use std::path::Path;

use crate::error::GitError;
use crate::object::GitOid;

/// The file, relative to a git directory, that lists shallow boundary commits.
pub const SHALLOW_FILE: &str = "shallow";

/// Read the shallow boundary commits of the git directory `git_dir`.
///
/// Returns an empty set when the repository is not shallow (no `shallow`
/// file). Blank lines are ignored.
///
/// # Errors
/// [`GitError::Io`] if the file exists but cannot be read, or
/// [`GitError::MalformedOid`] if a line is not a 40-hex oid.
pub fn read_shallow(git_dir: &Path) -> Result<BTreeSet<GitOid>, GitError> {
    let path = git_dir.join(SHALLOW_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(source) => return Err(GitError::Io { path, source }),
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(GitOid::from_hex)
        .collect()
}

/// Write `boundary` as the `shallow` file of `git_dir`, sorted, one oid per
/// line. Writes nothing when `boundary` is empty.
///
/// # Errors
/// [`GitError::Io`] if the file cannot be written.
pub fn write_shallow(git_dir: &Path, boundary: &BTreeSet<GitOid>) -> Result<(), GitError> {
    if boundary.is_empty() {
        return Ok(());
    }
    let mut out = String::with_capacity(boundary.len() * 41);
    for oid in boundary {
        out.push_str(&oid.hex());
        out.push('\n');
    }
    let path = git_dir.join(SHALLOW_FILE);
    std::fs::write(&path, out).map_err(|source| GitError::Io { path, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_file_means_not_shallow() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_shallow(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn reads_what_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let a = GitOid::from_bytes([1; 20]);
        let b = GitOid::from_bytes([2; 20]);
        let set: BTreeSet<GitOid> = [b, a].into_iter().collect();
        write_shallow(dir.path(), &set).unwrap();
        assert_eq!(read_shallow(dir.path()).unwrap(), set);
    }

    #[test]
    fn tolerates_blank_lines_and_rejects_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let hex = GitOid::from_bytes([7; 20]).hex();
        std::fs::write(dir.path().join(SHALLOW_FILE), format!("\n{hex}\n\n")).unwrap();
        assert_eq!(read_shallow(dir.path()).unwrap().len(), 1);
        std::fs::write(dir.path().join(SHALLOW_FILE), "not-an-oid\n").unwrap();
        assert!(read_shallow(dir.path()).is_err());
    }

    #[test]
    fn empty_boundary_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        write_shallow(dir.path(), &BTreeSet::new()).unwrap();
        assert!(!dir.path().join(SHALLOW_FILE).exists());
    }
}
