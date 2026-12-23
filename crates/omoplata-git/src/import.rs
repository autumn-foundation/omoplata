//! Import a git repository into the omoplata object store by walking the commit
//! graph from the repository's refs (M10).
//!
//! [`import_repo`] reads the repo's refs ([`crate::refs::read_refs`]), then walks
//! the commit DAG transitively from every ref — following commit `parents`,
//! commit `tree`s (and their subtrees), and annotated-tag targets — importing
//! every reachable blob and tree into the omoplata store and recording the
//! commit DAG and ref list. **I9 is enforced**: every reachable object is run
//! through [`crate::gate::roundtrip_ok`] (decode → re-encode → assert
//! byte-identical) before it is accepted; an object that does not round-trip
//! refuses the whole import.
//!
//! ## Tree mapping
//! Git's modes map one to one onto [`EntryKind`]s ([`mode_to_kind`],
//! [`kind_to_mode`]; ADR-0031): `100644` is a plain file, `100755` executable,
//! `120000` a symlink, `40000` a tree. Git also accepts a zero-padded `040000`,
//! which an omoplata tree does not keep apart, so exact git export
//! ([`crate::export::export_repo`]) still reconstructs from the git-side record
//! in [`GitImport::git_objects`], not from the omoplata trees.
//!
//! ## Shallow clones (issue #30)
//! A commit listed in `<git-dir>/shallow` is a **boundary**: its parents were
//! never fetched. Like git, import treats it as a root. It still round-trips
//! through I9 with its parent links intact, but the walk does not follow them,
//! and [`GitImport::shallow`] records it so export can write the same
//! `shallow` file back. A missing parent of a commit that is *not* a listed
//! boundary is real damage and fails with [`GitError::MissingParent`].
//!
//! ## Durability cost (issue #31)
//! Every blob and tree goes through one [`omoplata_store::ObjectBatch`], so the
//! import pays one durability barrier at the end instead of two flushes per
//! object.
//!
//! ## Packfiles
//! Both loose objects and packed objects (from `objects/pack/*.pack`, including
//! `OFS_DELTA`/`REF_DELTA` deltas) are decoded and merged into one oid-keyed
//! map before the walk, so a `git gc`'d repository imports identically to a
//! loose one. A reachable object absent from both sources is a genuine
//! corruption and fails with [`GitError::MissingObject`].

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use omoplata_store::{Blob, EntryKind, Object, ObjectBatch, ObjectId, Repository, Tree};

use crate::error::GitError;
use crate::gate::verify_repo;
use crate::gitdir::resolve_git_dir;
use crate::loose::walk_loose;
use crate::object::{encode, GitCommit, GitObject, GitOid};
use crate::pack::read_all_packs;
use crate::refs::read_refs;
use crate::shallow::read_shallow;

/// The result of importing a git repository into an omoplata store.
#[derive(Debug, Clone)]
pub struct GitImport {
    /// Map from each imported blob/tree git oid to the omoplata [`ObjectId`] it
    /// was written as. Commits and tags are not mapped (they are not stored as
    /// omoplata objects in v1); the commit DAG lives in [`Self::commit_dag`].
    pub oid_map: HashMap<GitOid, ObjectId>,
    /// Every reachable git object keyed by oid — the authoritative git-side
    /// record used for exact export (see "Tree mapping" in the module docs).
    pub git_objects: HashMap<GitOid, GitObject>,
    /// The commit DAG: each reachable commit's oid mapped to its parsed
    /// [`GitCommit`] (`tree`, `parents`, `author`, `committer`, `message`).
    pub commit_dag: HashMap<GitOid, GitCommit>,
    /// The repository's refs (`HEAD`, branches, tags), name-sorted, as read at
    /// import time — the roots of the walk.
    pub refs: Vec<(String, GitOid)>,
    /// Number of blob objects imported.
    pub blobs: usize,
    /// Number of tree objects imported.
    pub trees: usize,
    /// Number of commit objects reachable and recorded in the DAG.
    pub commits: usize,
    /// Number of annotated-tag objects reachable and recorded.
    pub tags: usize,
    /// Shallow boundary commits that were reached and imported as roots
    /// (issue #30). Empty for a complete repository.
    pub shallow: BTreeSet<GitOid>,
}

impl GitImport {
    /// Number of `git oid → omoplata ObjectId` mappings recorded (blobs+trees).
    #[must_use]
    pub fn mapping_count(&self) -> usize {
        self.oid_map.len()
    }

    /// The commit a ref target ultimately names: `oid` itself for a commit, or
    /// the commit an annotated tag (or chain of tags) points at. `None` when
    /// the target is not a commit that was imported (e.g. a tag of a blob).
    #[must_use]
    pub fn peel_to_commit(&self, oid: GitOid) -> Option<GitOid> {
        let mut current = oid;
        // A tag chain longer than the object count would be a cycle.
        for _ in 0..=self.git_objects.len() {
            match self.git_objects.get(&current)? {
                GitObject::Commit(_) => return Some(current),
                GitObject::Tag(tag) => current = tag.object,
                GitObject::Tree(_) | GitObject::Blob(_) => return None,
            }
        }
        None
    }

    /// Whether `ancestor` is `descendant` or reachable from it through parent
    /// links recorded in [`Self::commit_dag`]. A shallow boundary ends a path.
    #[must_use]
    pub fn is_ancestor(&self, ancestor: GitOid, descendant: GitOid) -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![descendant];
        while let Some(oid) = stack.pop() {
            if oid == ancestor {
                return true;
            }
            if !seen.insert(oid) {
                continue;
            }
            if let Some(commit) = self.commit_dag.get(&oid) {
                stack.extend(commit.parents.iter().copied());
            }
        }
        false
    }

    /// The omoplata id of a git commit: the id of its root tree in the store
    /// (in omoplata a commit *is* its snapshot tree). Tags are peeled first.
    #[must_use]
    pub fn omo_id_of_commit(&self, oid: GitOid) -> Option<&ObjectId> {
        let commit = self.peel_to_commit(oid)?;
        let tree = self.commit_dag.get(&commit)?.tree;
        self.oid_map.get(&tree)
    }

    /// The commit oids of the DAG, newest-first: a reverse-topological order
    /// where every commit precedes its parents. Ties are broken by oid hex for
    /// determinism.
    ///
    /// Roots are the ref-pointed commits (and tag targets); the walk emits a
    /// child before any of its parents.
    #[must_use]
    pub fn commit_log(&self) -> Vec<GitOid> {
        // Kahn-style ordering on child→parent edges: emit a commit only once all
        // commits that list it as a parent have been emitted.
        let mut remaining_children: HashMap<GitOid, usize> = HashMap::new();
        for oid in self.commit_dag.keys() {
            remaining_children.entry(*oid).or_insert(0);
        }
        for commit in self.commit_dag.values() {
            for parent in &commit.parents {
                if self.commit_dag.contains_key(parent) {
                    *remaining_children.entry(*parent).or_insert(0) += 1;
                }
            }
        }
        let mut ready: Vec<GitOid> = remaining_children
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(oid, _)| *oid)
            .collect();
        ready.sort_by_key(|o| std::cmp::Reverse(o.hex()));
        let mut out = Vec::with_capacity(self.commit_dag.len());
        while let Some(oid) = ready.pop() {
            out.push(oid);
            if let Some(commit) = self.commit_dag.get(&oid) {
                let mut newly_ready = Vec::new();
                for parent in &commit.parents {
                    if let Some(n) = remaining_children.get_mut(parent) {
                        *n -= 1;
                        if *n == 0 {
                            newly_ready.push(*parent);
                        }
                    }
                }
                newly_ready.sort_by_key(|o| std::cmp::Reverse(o.hex()));
                ready.extend(newly_ready);
            }
        }
        out
    }
}

/// Map a git tree-entry mode to an omoplata [`EntryKind`].
///
/// # Errors
/// Returns [`GitError::UnsupportedMode`] for any unrecognized mode, such as
/// `160000` (a submodule).
pub fn mode_to_kind(mode: &str) -> Result<EntryKind, GitError> {
    match mode {
        "40000" | "040000" => Ok(EntryKind::Tree),
        "100644" => Ok(EntryKind::Blob),
        "100755" => Ok(EntryKind::Executable),
        "120000" => Ok(EntryKind::Symlink),
        other => Err(GitError::UnsupportedMode(other.to_owned())),
    }
}

/// The git tree-entry mode for an omoplata [`EntryKind`]: the inverse of
/// [`mode_to_kind`], except that git cannot say a file has conflicts (ADR-0032).
#[must_use]
pub const fn kind_to_mode(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Tree => "40000",
        EntryKind::Blob | EntryKind::Conflict => "100644",
        EntryKind::Executable | EntryKind::ConflictExecutable => "100755",
        EntryKind::Symlink => "120000",
    }
}

/// Import the git repo at `path` into `repo` by walking the commit graph from
/// its refs.
///
/// `path` may be a **worktree root** or a **git directory**: it is first passed
/// through [`resolve_git_dir`], so `omo git import <repo-root>` auto-descends
/// into `<repo-root>/.git` rather than importing nothing from a non-existent
/// `<repo-root>/objects`.
///
/// Enforces **I9**: [`verify_repo`] runs the round-trip gate over every object
/// first, and each reachable object is re-checked with
/// [`crate::gate::roundtrip_ok`] as it is visited — import is refused (an error
/// is returned) if any object fails. Starting from every ref, the walk follows
/// commit parents, commit trees (and subtrees), and tag targets, importing
/// blobs → [`Object::Blob`] and trees → [`Object::Tree`] and recording the
/// commit DAG and ref list on the returned [`GitImport`].
///
/// **Importing nothing is a failure, not a success.** A path with no resolvable
/// refs (e.g. an unborn `HEAD`), or from which zero objects are imported, is
/// refused with [`GitError::EmptyRepository`] rather than returning an empty
/// [`GitImport`] that claims success.
///
/// # Errors
/// Returns [`GitError::NotARepository`] if `path` is not a git repository;
/// [`GitError::EmptyRepository`] if the repository is empty or has no walkable
/// refs; [`GitError::MissingObject`] if a reachable object is absent from both
/// the loose store and the packfiles; [`GitError::MissingParent`] if a commit
/// that is not a shallow boundary names an absent parent; [`GitError::Pack`] on a malformed
/// packfile; [`GitError::Roundtrip`] on any object that does not re-encode
/// byte-identically; or any error from the gate, ref reading, an unsupported
/// tree-entry mode, or writing into the omoplata store.
pub fn import_repo(path: &Path, repo: &Repository) -> Result<GitImport, GitError> {
    let git_dir = resolve_git_dir(path)?;

    // I9 enforcement: refuse to import a repo whose objects do not round-trip
    // byte-identically (the gate now covers both loose and packed objects). The
    // gate also refuses an object-less repository, so a truly empty directory is
    // rejected here before any ref walk.
    verify_repo(&git_dir)?;

    // Load every loose *and* packed object into one oid-keyed map so the walk can
    // resolve children regardless of on-disk representation or order.
    let mut objects: HashMap<GitOid, GitObject> = HashMap::new();
    for (oid, object) in walk_loose(&git_dir)? {
        objects.insert(oid, object);
    }
    for (oid, object) in read_all_packs(&git_dir)? {
        objects.entry(oid).or_insert(object);
    }

    let refs = read_refs(&git_dir)?;
    if refs.is_empty() {
        // Objects may exist, but with no resolvable refs there are no roots to
        // walk: the import would silently import nothing. Refuse instead.
        return Err(GitError::EmptyRepository(path.to_path_buf()));
    }
    let boundary = read_shallow(&git_dir)?;
    let import = import_objects_with_boundary(&objects, &refs, &boundary, repo)?;
    if import.commits + import.trees + import.blobs + import.tags == 0 {
        // Refs resolved but nothing reachable was imported — treat as empty.
        return Err(GitError::EmptyRepository(path.to_path_buf()));
    }
    Ok(import)
}

/// Import an **in-memory** object set into `repo` by walking the reachable graph
/// from `refs` — the shared core behind both [`import_repo`] (which reads objects
/// off disk) and the wire fetch path ([`crate::fetch_local`], which receives a
/// packfile over `upload-pack` and decodes it in memory).
///
/// `objects` must be an oid-keyed map that already contains every object
/// reachable from `refs`; each is run through the I9 round-trip gate
/// ([`crate::gate::roundtrip_ok`]) as it is visited, and blobs/trees are written
/// into the omoplata store via the M6/M10 import mapping. `refs` are the roots of
/// the walk and are recorded verbatim on the returned [`GitImport`].
///
/// # Errors
/// Returns [`GitError::MissingObject`] if a reachable object is absent from
/// `objects`, [`GitError::Roundtrip`] on any object that does not re-encode
/// byte-identically, or any error from an unsupported tree-entry mode or writing
/// into the store.
pub fn import_objects(
    objects: &HashMap<GitOid, GitObject>,
    refs: Vec<(String, GitOid)>,
    repo: &Repository,
) -> Result<GitImport, GitError> {
    import_objects_with_boundary(objects, &refs, &BTreeSet::new(), repo)
}

/// [`import_objects`] for a shallow object set: every commit in `boundary` is
/// imported as a root, its parent links kept but not followed (issue #30).
///
/// All blobs and trees are written through one [`ObjectBatch`], so they become
/// visible together, after one durability barrier (issue #31). If the walk
/// fails, nothing is published.
///
/// # Errors
/// As [`import_objects`], plus [`GitError::MissingParent`] when a commit that
/// is not in `boundary` names a parent absent from `objects`.
pub fn import_objects_with_boundary(
    objects: &HashMap<GitOid, GitObject>,
    refs: &[(String, GitOid)],
    boundary: &BTreeSet<GitOid>,
    repo: &Repository,
) -> Result<GitImport, GitError> {
    let mut import = GitImport {
        oid_map: HashMap::new(),
        git_objects: HashMap::new(),
        commit_dag: HashMap::new(),
        refs: refs.to_vec(),
        blobs: 0,
        trees: 0,
        commits: 0,
        tags: 0,
        shallow: BTreeSet::new(),
    };
    let mut batch = repo.batch();

    // Walk the reachable set from every ref (depth-first over an explicit stack).
    let mut stack: Vec<GitOid> = refs.iter().map(|(_, oid)| *oid).collect();
    while let Some(oid) = stack.pop() {
        if import.git_objects.contains_key(&oid) {
            continue;
        }
        let object = resolve_object(oid, objects)?;
        // I9: every reachable object must round-trip byte-identically.
        crate::gate::roundtrip_ok(&encode(&object))?;
        match &object {
            GitObject::Commit(commit) => {
                import.commits += 1;
                import.commit_dag.insert(oid, commit.clone());
                stack.push(commit.tree);
                if boundary.contains(&oid) {
                    // A shallow boundary is a root, exactly as git treats it.
                    import.shallow.insert(oid);
                } else {
                    for parent in &commit.parents {
                        if !objects.contains_key(parent) {
                            return Err(GitError::MissingParent {
                                commit: oid.hex(),
                                parent: parent.hex(),
                            });
                        }
                        stack.push(*parent);
                    }
                }
            }
            GitObject::Tag(tag) => {
                import.tags += 1;
                // Follow the tag to its target object (usually a commit).
                stack.push(tag.object);
            }
            GitObject::Tree(entries) => {
                import.trees += 1;
                import_tree_object(oid, &object, objects, &mut batch, &mut import.oid_map)?;
                for entry in entries {
                    stack.push(GitOid::from_bytes(entry.oid));
                }
            }
            GitObject::Blob(bytes) => {
                import.blobs += 1;
                let id = batch.write(&Object::Blob(Blob::new(bytes.clone())))?;
                import.oid_map.insert(oid, id);
            }
        }
        import.git_objects.insert(oid, object);
    }

    batch.commit()?;
    Ok(import)
}

/// Resolve `oid` from the merged loose+packed object map, or report it missing.
fn resolve_object(
    oid: GitOid,
    objects: &HashMap<GitOid, GitObject>,
) -> Result<GitObject, GitError> {
    match objects.get(&oid) {
        Some(object) => Ok(object.clone()),
        None => Err(GitError::MissingObject(oid.hex())),
    }
}

/// Import a tree (recursing into subtrees), memoizing results in `oid_map`.
///
/// This mirrors the reachability walk's tree/blob handling but is written
/// recursively so a tree's omoplata [`ObjectId`] can be built from its children's
/// ids (the omoplata tree stores child ids, not git oids).
fn import_tree_object(
    oid: GitOid,
    object: &GitObject,
    objects: &HashMap<GitOid, GitObject>,
    batch: &mut ObjectBatch<'_>,
    oid_map: &mut HashMap<GitOid, ObjectId>,
) -> Result<ObjectId, GitError> {
    if let Some(id) = oid_map.get(&oid) {
        return Ok(id.clone());
    }
    let id = match object {
        GitObject::Blob(bytes) => batch.write(&Object::Blob(Blob::new(bytes.clone())))?,
        GitObject::Tree(entries) => {
            let mut tree = Tree::new();
            for entry in entries {
                let kind = mode_to_kind(&entry.mode)?;
                let child_oid = GitOid::from_bytes(entry.oid);
                let child_obj = resolve_object(child_oid, objects)?;
                let child_id = import_tree_object(child_oid, &child_obj, objects, batch, oid_map)?;
                tree.insert(entry.name.clone(), kind, child_id)?;
            }
            batch.write(&Object::Tree(tree))?
        }
        GitObject::Commit(_) | GitObject::Tag(_) => {
            return Err(GitError::UnsupportedMode(object.type_str().to_owned()));
        }
    };
    oid_map.insert(oid, id.clone());
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_mapping() {
        for kind in EntryKind::ALL {
            let read_back = mode_to_kind(kind_to_mode(kind)).unwrap();
            assert_eq!(read_back, kind.with_conflicts(false));
        }
        assert_eq!(mode_to_kind("040000").unwrap(), EntryKind::Tree);
        assert!(mode_to_kind("160000").is_err());
    }
}
