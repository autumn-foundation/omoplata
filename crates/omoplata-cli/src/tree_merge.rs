//! Whole-tree three-way merge, for merging git-side work into trunk
//! (ADR-0014).
//!
//! The merge runs per path over the flattened base, ours and theirs trees:
//!
//! * a path both sides left as they found it, or changed identically, keeps
//!   that content;
//! * a path only one side changed takes that side's content, including a
//!   deletion (so no one-sided edit is ever dropped: model property T1 in
//!   `verus/omoplata_git_bridge_model.rs`);
//! * a path both sides changed differently is merged by the path's driver
//!   through the kernel's admission gate (`omoplata_drivers::merge_terms`,
//!   ADR-0013), so a driver proposal reaches trunk only if the kernel checked
//!   it. Anything the gate does not admit, a modify/delete pair, or a binary
//!   file changed on both sides is a conflict.
//! * a conflict `ours` carries came back from git as marker text; it is read
//!   as the value it is before anything is compared (ADR-0032);
//! * executable bits merge separately from content ([`merge_file`], ADR-0031):
//!   `chmod +x` on one side and an edit on the other both reach the result. A
//!   symlink is taken whole from one side, never merged as text; two different
//!   changes to one are a conflict;
//! * a file in the result at a path another result path uses as a directory
//!   (one side added `x`, the other `x/y`) is a conflict: no tree can hold
//!   both, and building one would silently drop a side.
//!
//! The merge writes blobs and trees for its result but no ref; the caller
//! decides whether to land it.

use std::collections::BTreeSet;

use omoplata_algebra::FileTerm;
use omoplata_drivers::{TermMerge, Verdict};
use omoplata_store::{EntryKind, ObjectId, Repository};
use omoplata_work::{
    build_tree, flatten_tree, flatten_values, read_term, term_object, trivial_merge,
    PriorConflicts, TreeFile, TreeFiles, WorkError,
};

use crate::stats::{self, Sides};

/// Why a path could not be merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConflictKind {
    /// Both sides changed the content and the gated merge conflicts.
    Content,
    /// One side deleted the path and the other changed it.
    ModifyDelete,
    /// Both sides added or changed a file that is not UTF-8 text.
    Binary,
    /// Both sides changed the path and at least one made it a symlink.
    Symlink,
    /// One side has a file where the other has a directory of the same name.
    FileDirectory,
}

impl ConflictKind {
    pub(crate) const fn as_str(&self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::ModifyDelete => "modify/delete",
            Self::Binary => "binary",
            Self::Symlink => "symlink",
            Self::FileDirectory => "file/directory",
        }
    }
}

/// The result of [`merge_trees`].
#[derive(Debug, Clone)]
pub(crate) struct TreeMerge {
    /// The merged tree, when no path conflicts.
    pub tree: Option<ObjectId>,
    /// Paths that took their content from the other side (`theirs`).
    pub from_theirs: Vec<String>,
    /// Paths merged by a driver through the kernel gate.
    pub merged: Vec<String>,
    /// Paths that conflict, with the reason.
    pub conflicts: Vec<(String, ConflictKind)>,
}

/// Make room in `head` for a file at `path`, which it does not have, by dropping
/// what a tree cannot hold beside it: files under `path`, or a file at one of
/// its parent directories. That is how a change turns a directory into a symlink
/// (or a file into a directory).
///
/// Returns false, dropping nothing, if `head` holds one of those in a version
/// the change was not based on, or the change still has it.
pub(crate) fn make_room(
    head: &mut TreeFiles,
    base: &TreeFiles,
    change: &TreeFiles,
    path: &str,
) -> bool {
    let below = format!("{path}/");
    let parents = path.match_indices('/').map(|(i, _)| &path[..i]);
    let in_the_way: Vec<String> = head
        .range(below.clone()..)
        .map(|(p, _)| p.as_str())
        .take_while(|p| p.starts_with(&below))
        .chain(parents.filter(|p| head.contains_key(*p)))
        .map(str::to_owned)
        .collect();
    let replaced = |p: &String| head.get(p) == base.get(p) && !change.contains_key(p);
    if !in_the_way.iter().all(replaced) {
        return false;
    }
    for p in &in_the_way {
        head.remove(p);
    }
    true
}

/// `(file, path under it)` for every file in `files` that another path uses
/// as a directory. Only the first nested path is named per file.
fn file_directory_collisions(files: &TreeFiles) -> Vec<(String, String)> {
    files
        .keys()
        .filter_map(|file| {
            let dir = format!("{file}/");
            files
                .range(dir.clone()..)
                .next()
                .filter(|(nested, _)| nested.starts_with(&dir))
                .map(|(nested, _)| (file.clone(), nested.clone()))
        })
        .collect()
}

/// A side of a merge as a term, empty when the side lacks the path. `None` for
/// a symlink or a file that is not UTF-8.
pub(crate) fn side_term(
    repo: &Repository,
    file: Option<&TreeFile>,
) -> anyhow::Result<Option<FileTerm>> {
    file.map_or_else(
        || Ok(Some(FileTerm::from_text(""))),
        |file| Ok(read_term(repo, file)?),
    )
}

/// A path both sides changed, merged by [`merge_file`].
pub(crate) struct MergedFile {
    /// The merged file, stored.
    pub file: TreeFile,
    /// The gated merge behind its content, or `None` if only one side changed
    /// the content.
    pub gated: Option<TermMerge>,
}

/// Merge one path that [`trivial_merge`] did not decide. A missing `ours` (or
/// `base`) reads as an empty plain file.
///
/// The executable bit and the content are independent, so each is merged
/// three-way on its own. The bit always has an answer: when the sides differ,
/// one of them equals the base (X2 and X3 in
/// `verus/omoplata_file_kind_model.rs`).
///
/// Every merge of content is recorded for `omo stats`, whatever came of it.
pub(crate) fn merge_file(
    repo: &Repository,
    path: &str,
    base: Option<&TreeFile>,
    ours: Option<&TreeFile>,
    theirs: &TreeFile,
) -> anyhow::Result<Result<MergedFile, ConflictKind>> {
    let regular = |file: &TreeFile| file.kind.is_regular_file();
    let sides = Sides {
        base,
        ours,
        theirs: Some(theirs),
    };
    if !ours.is_none_or(regular) || !regular(theirs) {
        return Ok(Err(unmergeable(repo, path, sides, ConflictKind::Symlink)));
    }
    // A symlink's target is not an earlier version of a file's text.
    let base = base.filter(|file| regular(file));
    let executable = |file: Option<&TreeFile>| file.is_some_and(|file| file.kind.is_executable());
    let kind = if merge_bit(
        executable(base),
        ours.map_or_else(|| executable(Some(theirs)), |file| executable(Some(file))),
        executable(Some(theirs)),
    ) {
        EntryKind::Executable
    } else {
        EntryKind::Blob
    };

    // Whether the content has conflicts goes with the content, not the bit.
    let content = |file: &TreeFile| (file.id.clone(), file.kind.is_conflicted());
    let (base_content, ours_content) = (base.map(content), ours.map(content));
    if let Some(Some((id, conflicted))) = trivial_merge(
        base_content.as_ref(),
        ours_content.as_ref(),
        Some(&content(theirs)),
    ) {
        let file = TreeFile {
            kind: kind.with_conflicts(*conflicted),
            id: id.clone(),
        };
        return Ok(Ok(MergedFile { file, gated: None }));
    }
    let (Some(base), Some(left), Some(right)) = (
        side_term(repo, base)?,
        side_term(repo, ours)?,
        side_term(repo, Some(theirs))?,
    ) else {
        return Ok(Err(unmergeable(repo, path, sides, ConflictKind::Binary)));
    };
    // Every merge that reaches trunk passes the kernel's admission gate (I8): a
    // driver proposal the kernel cannot check is replaced by the kernel's own
    // merge or becomes a conflict, never landed as is.
    let gated = omoplata_drivers::merge_terms(path, &base, &left, &right)?;
    if let Verdict::Replaced { reason } | Verdict::Downgraded { reason } = &gated.verdict {
        eprintln!(
            "kernel: {path}: {} proposal not admitted ({reason})",
            gated.proposer
        );
    }
    let line_conflicts = omoplata_drivers::line_conflicts(&base, &left, &right);
    stats::record_merge(repo, path, sides, line_conflicts, &gated);
    let (kind, object) = term_object(kind, gated.merged.clone());
    let id = repo.write_object(&object)?;
    Ok(Ok(MergedFile {
        file: TreeFile { kind, id },
        gated: Some(gated),
    }))
}

/// `kind`, recorded for `omo stats` as a conflict at `path` that nothing can
/// merge (ADR-0036).
pub(crate) fn unmergeable(
    repo: &Repository,
    path: &str,
    sides: Sides<'_>,
    kind: ConflictKind,
) -> ConflictKind {
    stats::record_unmergeable(repo, path, sides, &kind);
    kind
}

/// Three-way merge of one bit: a side that differs from `base` wins.
const fn merge_bit(base: bool, ours: bool, theirs: bool) -> bool {
    if ours == base {
        theirs
    } else {
        ours
    }
}

/// Read back the conflicts `ours` holds from a git tree.
///
/// Git carries a conflict only as the marker text the bridge exported. That
/// text is read as an edit of what `ours` holds ([`PriorConflicts`]), so a
/// conflict git left alone or renamed is still a conflict and one git resolved
/// is resolved. Paths whose markers no longer form blocks are returned, their
/// content untouched.
fn adopt_conflicts(
    repo: &Repository,
    ours: &TreeFiles,
    git: &mut TreeFiles,
) -> anyhow::Result<Vec<String>> {
    if !ours.values().any(|f| f.kind.is_conflicted()) {
        return Ok(Vec::new());
    }
    let prior = PriorConflicts::new(repo, ours.clone(), |path| !git.contains_key(path))?;
    let mut broken = Vec::new();
    for (path, file) in git.iter_mut() {
        if !file.kind.is_regular_file() {
            continue;
        }
        let text = || Ok(read_term(repo, file)?.map(|term| term.render()));
        match prior.recognize(path, &file.id, text) {
            Ok(Some(term)) => {
                let (kind, object) = term_object(file.kind, term);
                let id = repo.write_object(&object)?;
                *file = TreeFile { kind, id };
            }
            Ok(None) => {}
            Err(WorkError::HalfResolved { path }) => broken.push(path),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(broken)
}

/// The imported `git` tree as trunk content succeeding `ours`: conflicts that
/// `ours` carries and git did not resolve stay conflicts. If git changed
/// nothing, that is `ours` itself.
///
/// # Errors
///
/// When git holds a half-resolved conflict, which would otherwise enter trunk
/// as ordinary text.
pub(crate) fn succeed_with(
    repo: &Repository,
    ours: &ObjectId,
    git: &ObjectId,
) -> anyhow::Result<ObjectId> {
    let held = flatten_values(repo, ours)?;
    if !held.values().any(|f| f.kind.is_conflicted()) {
        return Ok(git.clone());
    }
    let mut files = flatten_tree(repo, git)?;
    let broken = adopt_conflicts(repo, &held, &mut files)?;
    anyhow::ensure!(
        broken.is_empty(),
        "git holds conflicts that were resolved only in part (their markers no longer form \
         blocks): {}; finish resolving them in git and import again",
        broken.join(", ")
    );
    if files == held {
        return Ok(ours.clone());
    }
    Ok(build_tree(repo, &files)?)
}

/// Restore kinds that `files` lost because an omo older than ADR-0031 imported
/// the git commit they came from.
///
/// `faithful` is that commit as imported now. `recorded` is the tree it was
/// recorded as then, or `None` if only its age is known. A path that was
/// recorded as a plain file and still is one takes its kind from `faithful`.
pub(crate) fn restore_kinds(
    files: &mut TreeFiles,
    recorded: Option<&TreeFiles>,
    faithful: &TreeFiles,
) {
    for (path, truth) in faithful {
        let was_plain =
            recorded.is_none_or(|r| r.get(path).is_some_and(|file| file.kind == EntryKind::Blob));
        if let Some(file) = files.get_mut(path) {
            let conflicted = file.kind.is_conflicted();
            let plain = file.kind.with_conflicts(false) == EntryKind::Blob;
            // Text with conflicts is no link target, so it stays a file.
            if was_plain && plain && (truth.kind.is_regular_file() || !conflicted) {
                file.kind = truth.kind.with_conflicts(conflicted);
            }
        }
    }
}

/// Three-way merge the trees `base`, `ours` and `theirs`. See the module docs.
pub(crate) fn merge_trees(
    repo: &Repository,
    base: &ObjectId,
    ours: &TreeFiles,
    theirs: &ObjectId,
) -> anyhow::Result<TreeMerge> {
    let mut base = flatten_tree(repo, base)?;
    let mut theirs = flatten_tree(repo, theirs)?;
    // Both came from git. A base that cannot be read as the conflict ours
    // holds is older than it, and merges as the text it is.
    adopt_conflicts(repo, ours, &mut base)?;
    let half_resolved = adopt_conflicts(repo, ours, &mut theirs)?;
    let paths: BTreeSet<&String> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();

    let mut result = TreeFiles::new();
    let mut from_theirs = Vec::new();
    let mut merged = Vec::new();
    let mut conflicts = Vec::new();
    for path in paths {
        let (b, o, t) = (base.get(path), ours.get(path), theirs.get(path));
        // Before the one-sided rule: git being the only side that changed the
        // file does not make a half-resolved conflict acceptable content.
        if t != b && half_resolved.contains(path) {
            conflicts.push((path.clone(), ConflictKind::Content));
            continue;
        }
        if let Some(pick) = trivial_merge(b, o, t) {
            if pick != o {
                from_theirs.push(path.clone());
            }
            if let Some(file) = pick {
                result.insert(path.clone(), file.clone());
            }
            continue;
        }
        let sides = Sides {
            base: b,
            ours: o,
            theirs: t,
        };
        let (Some(_), Some(t)) = (o, t) else {
            let kind = unmergeable(repo, path, sides, ConflictKind::ModifyDelete);
            conflicts.push((path.clone(), kind));
            continue;
        };
        match merge_file(repo, path, b, o, t)? {
            Ok(MergedFile { gated, .. }) if gated.as_ref().is_some_and(|g| g.fresh > 0) => {
                conflicts.push((path.clone(), ConflictKind::Content));
            }
            Ok(MergedFile { file, .. }) => {
                result.insert(path.clone(), file);
                merged.push(path.clone());
            }
            Err(kind) => conflicts.push((path.clone(), kind)),
        }
    }
    for (file, nested) in file_directory_collisions(&result) {
        let sides = Sides {
            base: base.get(&file),
            ours: ours.get(&file),
            theirs: theirs.get(&file),
        };
        let kind = unmergeable(repo, &file, sides, ConflictKind::FileDirectory);
        conflicts.push((file, kind));
        conflicts.push((nested, ConflictKind::FileDirectory));
    }
    conflicts.sort_by(|a, b| a.0.cmp(&b.0));
    conflicts.dedup();
    let tree = if conflicts.is_empty() {
        Some(build_tree(repo, &result)?)
    } else {
        None
    };
    Ok(TreeMerge {
        tree,
        from_theirs,
        merged,
        conflicts,
    })
}

/// Replay the edit `base -> tip` onto `onto`: the tree of `onto` with that edit
/// applied, for a change whose place in its stack moved (ADR-0035).
///
/// Text changed on both sides is merged through the gate, and what does not
/// merge is carried as conflict values, so one conflict does not stop a stack.
/// A path that cannot hold one is the only thing that does; then the paths and
/// the reasons are returned, in words, and there is no tree.
pub(crate) fn rebase_tree(
    repo: &Repository,
    base: &ObjectId,
    onto: &ObjectId,
    tip: &ObjectId,
) -> anyhow::Result<Result<ObjectId, String>> {
    if onto == base || onto == tip {
        return Ok(Ok(tip.clone()));
    }
    if tip == base {
        return Ok(Ok(onto.clone()));
    }
    let base = flatten_values(repo, base)?;
    let onto = flatten_values(repo, onto)?;
    let tip = flatten_values(repo, tip)?;
    let paths: BTreeSet<&String> = base.keys().chain(onto.keys()).chain(tip.keys()).collect();
    let mut result = TreeFiles::new();
    let mut blocked = Vec::new();
    for path in paths {
        let (b, o, t) = (base.get(path), onto.get(path), tip.get(path));
        let file = match (trivial_merge(b, o, t), t) {
            (Some(pick), _) => pick.cloned(),
            (None, Some(theirs)) if b.is_none() || o.is_some() => {
                match merge_file(repo, path, b, o, theirs)? {
                    Ok(merged) => Some(merged.file),
                    Err(kind) => {
                        blocked.push((path.clone(), kind));
                        None
                    }
                }
            }
            (None, _) => {
                let sides = Sides {
                    base: b,
                    ours: o,
                    theirs: t,
                };
                let kind = unmergeable(repo, path, sides, ConflictKind::ModifyDelete);
                blocked.push((path.clone(), kind));
                None
            }
        };
        if let Some(file) = file {
            result.insert(path.clone(), file);
        }
    }
    for (file, _) in file_directory_collisions(&result) {
        let sides = Sides {
            base: base.get(&file),
            ours: onto.get(&file),
            theirs: tip.get(&file),
        };
        let kind = unmergeable(repo, &file, sides, ConflictKind::FileDirectory);
        blocked.push((file, kind));
    }
    if blocked.is_empty() {
        return Ok(Ok(build_tree(repo, &result)?));
    }
    let blocked: Vec<String> = blocked
        .iter()
        .map(|(path, kind)| format!("{path} ({})", kind.as_str()))
        .collect();
    Ok(Err(format!(
        "both changed {} and it cannot hold a conflict value",
        blocked.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn store() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        (dir, repo)
    }

    fn tree(repo: &Repository, files: &[(&str, &[u8])]) -> ObjectId {
        let files: Vec<_> = files
            .iter()
            .map(|(path, bytes)| (*path, EntryKind::Blob, *bytes))
            .collect();
        kinds_tree(repo, &files)
    }

    fn kinds_tree(repo: &Repository, files: &[(&str, EntryKind, &[u8])]) -> ObjectId {
        let flat = files
            .iter()
            .map(|(path, kind, bytes)| {
                let id = repo.write_blob(bytes.to_vec()).unwrap();
                ((*path).to_owned(), TreeFile { kind: *kind, id })
            })
            .collect();
        build_tree(repo, &flat).unwrap()
    }

    fn merge_trees(
        repo: &Repository,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
    ) -> anyhow::Result<TreeMerge> {
        super::merge_trees(repo, base, &flatten_tree(repo, ours)?, theirs)
    }

    fn contents(repo: &Repository, id: &ObjectId) -> BTreeMap<String, String> {
        flatten_tree(repo, id)
            .unwrap()
            .into_iter()
            .map(|(p, f)| (p, read_term(repo, &f).unwrap().unwrap().render()))
            .collect()
    }

    #[test]
    fn one_sided_changes_from_either_side_survive() {
        let (_d, repo) = store();
        let base = tree(
            &repo,
            &[
                ("keep", b"k"),
                ("ours", b"o0"),
                ("theirs", b"t0"),
                ("gone", b"g"),
            ],
        );
        let ours = tree(
            &repo,
            &[
                ("keep", b"k"),
                ("ours", b"o1"),
                ("theirs", b"t0"),
                ("gone", b"g"),
                ("new_o", b"n"),
            ],
        );
        let theirs = tree(
            &repo,
            &[
                ("keep", b"k"),
                ("ours", b"o0"),
                ("theirs", b"t1"),
                ("new_t/x", b"x"),
            ],
        );
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert!(m.conflicts.is_empty());
        let got = contents(&repo, m.tree.as_ref().unwrap());
        let want: BTreeMap<String, String> = [
            ("keep", "k"),
            ("new_o", "n"),
            ("new_t/x", "x"),
            ("ours", "o1"),
            ("theirs", "t1"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .collect();
        assert_eq!(got, want, "theirs' deletion of `gone` is kept too");
        assert_eq!(m.from_theirs, ["gone", "new_t/x", "theirs"]);
        assert!(m.merged.is_empty());
    }

    #[test]
    fn nothing_new_on_one_side_returns_the_other_tree() {
        let (_d, repo) = store();
        let base = tree(&repo, &[("a", b"1")]);
        let ours = tree(&repo, &[("a", b"2"), ("b", b"3")]);
        let m = merge_trees(&repo, &base, &ours, &base).unwrap();
        assert_eq!(m.tree.as_ref(), Some(&ours));
        let m = merge_trees(&repo, &base, &base, &ours).unwrap();
        assert_eq!(m.tree.as_ref(), Some(&ours));
        let m = merge_trees(&repo, &base, &ours, &ours).unwrap();
        assert_eq!(m.tree.as_ref(), Some(&ours));
    }

    #[test]
    fn same_file_edits_merge_through_the_gate() {
        let (_d, repo) = store();
        let base = tree(&repo, &[("lib.rs", b"fn a() {}\n\nfn b() {}\n")]);
        let ours = tree(&repo, &[("lib.rs", b"fn a() { 1; }\n\nfn b() {}\n")]);
        let theirs = tree(&repo, &[("lib.rs", b"fn a() {}\n\nfn b() { 2; }\n")]);
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert_eq!(m.merged, ["lib.rs"]);
        let got = contents(&repo, m.tree.as_ref().unwrap());
        assert_eq!(got["lib.rs"], "fn a() { 1; }\n\nfn b() { 2; }\n");
    }

    #[test]
    fn conflicts_are_reported_and_no_tree_is_made() {
        let (_d, repo) = store();
        let base = tree(
            &repo,
            &[("t.txt", b"x\n"), ("md", b"m\n"), ("bin", b"\xff\x00")],
        );
        let ours = tree(
            &repo,
            &[("t.txt", b"ours\n"), ("md", b"m2\n"), ("bin", b"\xff\x01")],
        );
        let theirs = tree(&repo, &[("t.txt", b"theirs\n"), ("bin", b"\xff\x02")]);
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert!(m.tree.is_none());
        assert_eq!(
            m.conflicts,
            [
                ("bin".to_owned(), ConflictKind::Binary),
                ("md".to_owned(), ConflictKind::ModifyDelete),
                ("t.txt".to_owned(), ConflictKind::Content),
            ]
        );
    }

    #[test]
    fn a_file_against_a_directory_is_a_conflict_not_a_lost_side() {
        let (_d, repo) = store();
        let base = tree(&repo, &[("keep", b"k")]);
        let ours = tree(&repo, &[("keep", b"k"), ("x", b"file"), ("x.rs", b"r")]);
        let theirs = tree(&repo, &[("keep", b"k"), ("x/y", b"nested")]);
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert!(m.tree.is_none(), "no tree may drop either side");
        assert_eq!(
            m.conflicts,
            [
                ("x".to_owned(), ConflictKind::FileDirectory),
                ("x/y".to_owned(), ConflictKind::FileDirectory),
            ]
        );
        // The same collision the other way round.
        let m = merge_trees(&repo, &base, &theirs, &ours).unwrap();
        assert!(m.tree.is_none());
        // `build` refuses it outright as a backstop.
        let mut flat = flatten_tree(&repo, &ours).unwrap();
        flat.extend(flatten_tree(&repo, &theirs).unwrap());
        assert!(build_tree(&repo, &flat).is_err());
    }

    /// Trunk holding one conflict beside an ordinary file, and the tree git
    /// reads back after the bridge exported it.
    fn exported_conflict(repo: &Repository) -> (ObjectId, String, BTreeMap<String, String>) {
        let text = FileTerm::from_text;
        let conflicted = omoplata_drivers::merge_terms(
            "a.txt",
            &text("top\nx\nend\n"),
            &text("top\nL\nend\n"),
            &text("top\nR\nend\n"),
        )
        .unwrap()
        .merged;
        let marked = conflicted.render();
        let mut files = TreeFiles::new();
        for (path, term) in [("a.txt", conflicted), ("b.txt", text("b\n"))] {
            let (kind, object) = term_object(EntryKind::Blob, term);
            let id = repo.write_object(&object).unwrap();
            files.insert(path.to_owned(), TreeFile { kind, id });
        }
        let ours = build_tree(repo, &files).unwrap();
        let in_git = [("a.txt", marked.as_str()), ("b.txt", "b\n")]
            .map(|(p, t)| (p.to_owned(), t.to_owned()));
        (ours, marked, in_git.into())
    }

    fn git_tree(repo: &Repository, files: &BTreeMap<String, String>) -> ObjectId {
        let files: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_bytes()))
            .collect();
        tree(repo, &files)
    }

    #[test]
    fn a_conflict_git_left_alone_is_still_a_conflict() {
        let (_d, repo) = store();
        let (ours, marked, mut files) = exported_conflict(&repo);
        let base = git_tree(&repo, &files);
        assert_eq!(succeed_with(&repo, &ours, &base).unwrap(), ours);

        files.insert("b.txt".into(), "b2\n".into());
        files.insert("a.txt".into(), marked.replace("end", "END"));
        let theirs = git_tree(&repo, &files);
        let next = succeed_with(&repo, &ours, &theirs).unwrap();
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert_eq!(m.tree.as_ref(), Some(&next));
        let kept = &omoplata_work::read_terms(&repo, &next).unwrap()["a.txt"];
        assert_eq!(kept.conflicts().count(), 1);
        assert!(kept.conflicts().next().unwrap().base.is_some());
    }

    #[test]
    fn a_conflict_git_resolved_is_resolved_and_a_broken_one_is_refused() {
        let (_d, repo) = store();
        let (ours, marked, mut files) = exported_conflict(&repo);
        let base = git_tree(&repo, &files);
        files.insert("a.txt".into(), "top\nboth\nend\n".into());
        let theirs = git_tree(&repo, &files);
        assert_eq!(succeed_with(&repo, &ours, &theirs).unwrap(), theirs);
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert_eq!(m.tree, Some(theirs));

        files.insert("a.txt".into(), marked.replace("=======\n", ""));
        let theirs = git_tree(&repo, &files);
        let err = succeed_with(&repo, &ours, &theirs).unwrap_err().to_string();
        assert!(err.contains("a.txt"), "{err}");
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert_eq!(m.conflicts, [("a.txt".to_owned(), ConflictKind::Content)]);
    }

    #[test]
    fn a_conflict_git_renamed_is_still_a_conflict() {
        let (_d, repo) = store();
        let (ours, marked, mut files) = exported_conflict(&repo);
        let base = git_tree(&repo, &files);
        files.remove("a.txt");
        files.insert("moved.txt".into(), marked);
        let theirs = git_tree(&repo, &files);
        let next = succeed_with(&repo, &ours, &theirs).unwrap();
        let (before, after) = (
            flatten_tree(&repo, &ours).unwrap(),
            flatten_tree(&repo, &next).unwrap(),
        );
        assert_eq!(after.get("moved.txt"), before.get("a.txt"));
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert_eq!(m.tree, Some(next));
    }

    #[test]
    fn a_conflict_from_an_older_version_survives_an_edit_in_git() {
        let (_d, repo) = store();
        let (_, marked, mut files) = exported_conflict(&repo);
        // An older omo landed the conflict as this text and recorded it.
        let ours = git_tree(&repo, &files);
        let record = omoplata_work::ConflictProvenance {
            queue: "trunk".into(),
            path: "a.txt".into(),
            definition: None,
            change: "ws/a".into(),
            base: None,
            onto: vec!["L".into()],
            mine: vec!["R".into()],
            in_tree: false,
        };
        omoplata_work::save_provenance(&repo, &record).unwrap();
        assert_eq!(succeed_with(&repo, &ours, &ours).unwrap(), ours);

        files.insert("a.txt".into(), marked.replace("\nL\n", "\nL2\n"));
        let theirs = git_tree(&repo, &files);
        let next = succeed_with(&repo, &ours, &theirs).unwrap();
        let kept = &omoplata_work::read_terms(&repo, &next).unwrap()["a.txt"];
        assert_eq!(kept.conflicts().count(), 1);
        let held = flatten_values(&repo, &ours).unwrap();
        let m = super::merge_trees(&repo, &ours, &held, &theirs).unwrap();
        assert_eq!(m.tree, Some(next));

        files.insert("a.txt".into(), marked.replace("=======\n", ""));
        assert!(succeed_with(&repo, &ours, &git_tree(&repo, &files)).is_err());
    }

    #[test]
    fn a_conflict_and_an_executable_bit_do_not_disturb_each_other() {
        let (_d, repo) = store();
        let (ours, marked, files) = exported_conflict(&repo);
        let base = git_tree(&repo, &files);
        let theirs = kinds_tree(
            &repo,
            &[("a.txt", EXEC, marked.as_bytes()), ("b.txt", PLAIN, b"b\n")],
        );
        let next = succeed_with(&repo, &ours, &theirs).unwrap();
        let (before, after) = (
            flatten_tree(&repo, &ours).unwrap(),
            flatten_tree(&repo, &next).unwrap(),
        );
        assert_eq!(after["a.txt"].kind, EntryKind::ConflictExecutable);
        assert_eq!(after["a.txt"].id, before["a.txt"].id);
        let m = merge_trees(&repo, &base, &ours, &theirs).unwrap();
        assert_eq!(m.tree, Some(next));
    }

    #[test]
    fn trivial_matches_the_model() {
        let (_d, repo) = store();
        let a = repo.write_blob(b"a".to_vec()).unwrap();
        let b = repo.write_blob(b"b".to_vec()).unwrap();
        let c = repo.write_blob(b"c".to_vec()).unwrap();
        // Nobody changed it; both changed it the same way; one side changed it.
        assert_eq!(trivial_merge(Some(&a), Some(&a), Some(&a)), Some(Some(&a)));
        assert_eq!(trivial_merge(Some(&a), Some(&b), Some(&b)), Some(Some(&b)));
        assert_eq!(trivial_merge(Some(&a), Some(&b), Some(&a)), Some(Some(&b)));
        assert_eq!(trivial_merge(Some(&a), Some(&a), Some(&c)), Some(Some(&c)));
        assert_eq!(trivial_merge(Some(&a), Some(&a), None), Some(None));
        assert_eq!(trivial_merge(None, None, Some(&c)), Some(Some(&c)));
        // Both changed it differently: a driver must decide.
        assert_eq!(trivial_merge(Some(&a), Some(&b), Some(&c)), None);
        assert_eq!(trivial_merge(Some(&a), None, Some(&c)), None);
    }

    const PLAIN: EntryKind = EntryKind::Blob;
    const EXEC: EntryKind = EntryKind::Executable;
    const LINK: EntryKind = EntryKind::Symlink;

    #[test]
    fn a_chmod_and_an_edit_of_one_file_both_survive() {
        let (_d, repo) = store();
        let base = kinds_tree(&repo, &[("run", PLAIN, b"a\n")]);
        let chmod = kinds_tree(&repo, &[("run", EXEC, b"a\n")]);
        let edit = kinds_tree(&repo, &[("run", PLAIN, b"b\n")]);
        let both = kinds_tree(&repo, &[("run", EXEC, b"b\n")]);
        for (ours, theirs) in [(&chmod, &edit), (&edit, &chmod)] {
            let m = merge_trees(&repo, &base, ours, theirs).unwrap();
            assert_eq!(m.tree.as_ref(), Some(&both));
        }
        // And the other way: dropping the bit survives an edit.
        let m = merge_trees(&repo, &chmod, &base, &both).unwrap();
        assert_eq!(m.tree.as_ref(), Some(&edit));
    }

    #[test]
    fn symlinks_are_taken_whole_or_conflict() {
        let (_d, repo) = store();
        let base = kinds_tree(&repo, &[("l", LINK, b"a")]);
        let moved = kinds_tree(&repo, &[("l", LINK, b"b")]);
        let elsewhere = kinds_tree(&repo, &[("l", LINK, b"c")]);
        let file = kinds_tree(&repo, &[("l", PLAIN, b"text\n")]);
        let m = merge_trees(&repo, &base, &base, &moved).unwrap();
        assert_eq!(m.tree.as_ref(), Some(&moved));
        let m = merge_trees(&repo, &base, &file, &base).unwrap();
        assert_eq!(m.tree.as_ref(), Some(&file));
        for (ours, theirs) in [(&moved, &elsewhere), (&moved, &file), (&file, &moved)] {
            let m = merge_trees(&repo, &base, ours, theirs).unwrap();
            assert!(m.tree.is_none());
            assert_eq!(m.conflicts, [("l".to_owned(), ConflictKind::Symlink)]);
        }
    }

    #[test]
    fn only_kinds_an_old_import_lost_are_restored() {
        let (_d, repo) = store();
        let flat = |files: &[(&str, EntryKind, &[u8])]| {
            flatten_tree(&repo, &kinds_tree(&repo, files)).unwrap()
        };
        let faithful = flat(&[("l", LINK, b"t"), ("run", EXEC, b"r"), ("kept", EXEC, b"k")]);
        let recorded = flat(&[
            ("l", PLAIN, b"t"),
            ("run", PLAIN, b"r"),
            ("kept", EXEC, b"k"),
        ]);
        // `kept` had its bit recorded, so losing it since was a real change.
        let now = flat(&[
            ("l", PLAIN, b"t"),
            ("run", PLAIN, b"r2"),
            ("kept", PLAIN, b"k"),
        ]);
        let mut files = now.clone();
        restore_kinds(&mut files, Some(&recorded), &faithful);
        assert_eq!(
            files,
            flat(&[
                ("l", LINK, b"t"),
                ("run", EXEC, b"r2"),
                ("kept", PLAIN, b"k")
            ])
        );
        let mut files = now;
        restore_kinds(&mut files, None, &faithful);
        assert_eq!(files["kept"].kind, EXEC);
    }

    #[test]
    fn a_directory_makes_room_for_a_symlink_only_if_the_head_left_it_alone() {
        let (_d, repo) = store();
        let flat = |files: &[(&str, EntryKind, &[u8])]| {
            flatten_tree(&repo, &kinds_tree(&repo, files)).unwrap()
        };
        let base = flat(&[
            ("d/a", PLAIN, b"1"),
            ("d/b", PLAIN, b"2"),
            ("d.x", PLAIN, b"3"),
        ]);
        let change = flat(&[("d", LINK, b"elsewhere"), ("d.x", PLAIN, b"3")]);
        let mut head = base.clone();
        assert!(make_room(&mut head, &base, &change, "d"));
        assert_eq!(head.keys().collect::<Vec<_>>(), ["d.x"]);
        // Someone else changed a file in the directory meanwhile.
        let edited = flat(&[("d/a", PLAIN, b"1"), ("d/b", PLAIN, b"new")]);
        let mut head = edited.clone();
        assert!(!make_room(&mut head, &base, &change, "d"));
        assert_eq!(head, edited);
        // The other way round: a symlink becomes a directory.
        let mut head = change.clone();
        assert!(make_room(&mut head, &change, &base, "d/a"));
        assert!(!head.contains_key("d"));
    }
}
