//! Finding the objects a git repository lost (ADR-0036, issue #77).
//!
//! [`crate::verify_repo`] checks every object that is there. An object that is
//! gone leaves nothing to check, so this walks the other way: from the refs to
//! everything git needs to read them.

use std::collections::HashSet;
use std::path::Path;

use crate::error::GitError;
use crate::native::GitObjectSource;
use crate::object::{oid, GitObject, GitOid};
use crate::refs::read_refs;
use crate::shallow::read_shallow;

/// An object that a repository needs and does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingObject {
    /// The object.
    pub oid: GitOid,
    /// What names it: a ref, or the kind and id of an object.
    pub needed_by: String,
}

/// The objects that the refs of the git directory `git_dir` need, directly or
/// through other objects, and that it does not have.
///
/// The parents of a shallow boundary commit and the commits of submodules are
/// not needed. `None` if objects may be absent by design, so that nothing can be
/// said: a partial clone, or a repository that borrows from another one.
///
/// # Errors
/// Any error from reading the refs, or an object that exists.
pub fn missing_objects(git_dir: &Path) -> Result<Option<Vec<MissingObject>>, GitError> {
    if may_lack_objects(git_dir)? {
        return Ok(None);
    }
    // The refs come first: what they name was written before them.
    let mut todo: Vec<(GitOid, String)> = read_refs(git_dir)?
        .into_iter()
        .map(|(name, oid)| (oid, name))
        .collect();
    let boundary = read_shallow(git_dir)?;
    let mut src = GitObjectSource::new(git_dir);
    // Git knows the empty tree without storing it.
    let mut seen = HashSet::from([oid(&GitObject::Tree(Vec::new()))]);
    let mut missing = Vec::new();
    while let Some((id, needed_by)) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(object) = src.get(id)? else {
            missing.push(MissingObject { oid: id, needed_by });
            continue;
        };
        let name = format!("{} {}", object.type_str(), id.hex());
        let needs: Vec<GitOid> = match object {
            GitObject::Blob(_) => Vec::new(),
            GitObject::Tree(entries) => entries
                .iter()
                .filter(|entry| entry.mode != "160000")
                .map(|entry| GitOid::from_bytes(entry.oid))
                .collect(),
            GitObject::Commit(commit) if boundary.contains(&id) => vec![commit.tree],
            GitObject::Commit(commit) => [vec![commit.tree], commit.parents].concat(),
            GitObject::Tag(tag) => vec![tag.object],
        };
        todo.extend(needs.into_iter().map(|need| (need, name.clone())));
    }
    if !missing.is_empty() {
        // A `git gc` that ran meanwhile moves loose objects into a pack that was
        // not there when the packs were read.
        let mut again = GitObjectSource::new(git_dir);
        let mut gone = Vec::new();
        for object in missing {
            if !again.contains(object.oid)? {
                gone.push(object);
            }
        }
        missing = gone;
    }
    missing.sort_by_key(|object| object.oid.hex());
    Ok(Some(missing))
}

/// Whether `git_dir` is a partial clone or has alternates.
fn may_lack_objects(git_dir: &Path) -> Result<bool, GitError> {
    let objects = git_dir.join("objects");
    if objects.join("info/alternates").is_file() {
        return Ok(true);
    }
    let pack = objects.join("pack");
    let entries = match std::fs::read_dir(&pack) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(GitError::Io { path: pack, source }),
    };
    for entry in entries {
        let entry = entry.map_err(|source| GitError::Io {
            path: pack.clone(),
            source,
        })?;
        if entry.path().extension().is_some_and(|e| e == "promisor") {
            return Ok(true);
        }
    }
    Ok(false)
}
