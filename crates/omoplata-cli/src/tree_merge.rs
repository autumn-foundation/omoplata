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
//!   through the kernel's admission gate (`omoplata_drivers::admitted_merge`,
//!   ADR-0013), so a driver proposal reaches trunk only if the kernel checked
//!   it. Anything the gate does not admit, a modify/delete pair, or a binary
//!   file changed on both sides is a conflict.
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

use omoplata_drivers::{GatedMerge, MergeInput, Verdict};
use omoplata_store::{EntryKind, Object, ObjectId, Repository};
use omoplata_work::{build_tree, flatten_tree, TreeFile, TreeFiles};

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

/// The UTF-8 text of the blob `id`, or `None` if it is not text.
fn blob_text(repo: &Repository, id: &ObjectId) -> anyhow::Result<Option<String>> {
    let Object::Blob(blob) = repo.read_object(id)? else {
        anyhow::bail!("{id} is not a blob");
    };
    Ok(String::from_utf8(blob.bytes().to_vec()).ok())
}

/// The text of `file`, or `None` for a symlink or a file that is not UTF-8.
pub(crate) fn file_text(repo: &Repository, file: &TreeFile) -> anyhow::Result<Option<String>> {
    if file.kind.is_regular_file() {
        blob_text(repo, &file.id)
    } else {
        Ok(None)
    }
}

/// A path both sides changed, merged by [`merge_file`].
pub(crate) struct MergedFile {
    /// The merged kind: plain or executable.
    pub kind: EntryKind,
    pub content: MergedContent,
}

pub(crate) enum MergedContent {
    /// Only one side changed the content: this blob holds it.
    Unchanged(ObjectId),
    /// Both sides changed the content, so the kernel gate decided it.
    Gated(Box<GatedMerge>),
}

/// Merge one path that [`trivial`] did not decide. A missing `ours` (or
/// `base`) reads as an empty plain file.
///
/// The executable bit and the content are independent, so each is merged
/// three-way on its own. The bit always has an answer: when the sides differ,
/// one of them equals the base (X2 and X3 in
/// `verus/omoplata_file_kind_model.rs`).
pub(crate) fn merge_file(
    repo: &Repository,
    path: &str,
    base: Option<&TreeFile>,
    ours: Option<&TreeFile>,
    theirs: &TreeFile,
) -> anyhow::Result<Result<MergedFile, ConflictKind>> {
    let regular = |file: &TreeFile| file.kind.is_regular_file();
    if !ours.is_none_or(regular) || !regular(theirs) {
        return Ok(Err(ConflictKind::Symlink));
    }
    // A symlink's target is not an earlier version of a file's text.
    let base = base.filter(|file| regular(file));
    let executable =
        |file: Option<&TreeFile>| file.is_some_and(|file| file.kind == EntryKind::Executable);
    let kind = if merge_bit(
        executable(base),
        ours.map_or_else(|| executable(Some(theirs)), |file| executable(Some(file))),
        executable(Some(theirs)),
    ) {
        EntryKind::Executable
    } else {
        EntryKind::Blob
    };

    let id = |file: Option<&TreeFile>| file.map(|file| file.id.clone());
    let (base_id, ours_id) = (id(base), id(ours));
    if let Some(Some(id)) = trivial(base_id.as_ref(), ours_id.as_ref(), Some(&theirs.id)) {
        let content = MergedContent::Unchanged(id.clone());
        return Ok(Ok(MergedFile { kind, content }));
    }
    let text = |id: Option<&ObjectId>| {
        id.map_or_else(|| Ok(Some(String::new())), |id| blob_text(repo, id))
    };
    let (Some(base), Some(left), Some(right)) = (
        text(base_id.as_ref())?,
        text(ours_id.as_ref())?,
        text(Some(&theirs.id))?,
    ) else {
        return Ok(Err(ConflictKind::Binary));
    };
    // Every merge that reaches trunk passes the kernel's admission gate (I8): a
    // driver proposal the kernel cannot check is replaced by the kernel's own
    // merge or becomes a conflict, never landed as is.
    let gated = omoplata_drivers::admitted_merge(&MergeInput {
        base: &base,
        left: &left,
        right: &right,
        path,
    })?;
    if let Verdict::Replaced { reason } | Verdict::Downgraded { reason } = &gated.verdict {
        eprintln!(
            "kernel: {path}: {} proposal not admitted ({reason})",
            gated.proposer
        );
    }
    let content = MergedContent::Gated(Box::new(gated));
    Ok(Ok(MergedFile { kind, content }))
}

/// Three-way merge of one bit: a side that differs from `base` wins.
const fn merge_bit(base: bool, ours: bool, theirs: bool) -> bool {
    if ours == base {
        theirs
    } else {
        ours
    }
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
            if was_plain && file.kind == EntryKind::Blob {
                file.kind = truth.kind;
            }
        }
    }
}

/// The per-path decision that does not need a merge, or `None`
/// when both sides changed the path differently. `Some(None)` is a deletion.
///
/// This is `merge3` of the Verus model, path by path.
pub(crate) fn trivial<'a, T: PartialEq>(
    base: Option<&'a T>,
    ours: Option<&'a T>,
    theirs: Option<&'a T>,
) -> Option<Option<&'a T>> {
    if ours == theirs || theirs == base {
        Some(ours)
    } else if ours == base {
        Some(theirs)
    } else {
        None
    }
}

/// Three-way merge the trees `base`, `ours` and `theirs`. See the module docs.
pub(crate) fn merge_trees(
    repo: &Repository,
    base: &ObjectId,
    ours: &TreeFiles,
    theirs: &ObjectId,
) -> anyhow::Result<TreeMerge> {
    let base = flatten_tree(repo, base)?;
    let theirs = flatten_tree(repo, theirs)?;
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
        if let Some(pick) = trivial(b, o, t) {
            if pick != o {
                from_theirs.push(path.clone());
            }
            if let Some(file) = pick {
                result.insert(path.clone(), file.clone());
            }
            continue;
        }
        let (Some(_), Some(t)) = (o, t) else {
            conflicts.push((path.clone(), ConflictKind::ModifyDelete));
            continue;
        };
        let file = match merge_file(repo, path, b, o, t)? {
            Ok(file) => file,
            Err(kind) => {
                conflicts.push((path.clone(), kind));
                continue;
            }
        };
        let id = match file.content {
            MergedContent::Unchanged(id) => id,
            MergedContent::Gated(gated)
                if gated.is_admitted() && gated.output.conflicts.is_empty() =>
            {
                repo.write_blob(gated.output.merged.into_bytes())?
            }
            MergedContent::Gated(_) => {
                conflicts.push((path.clone(), ConflictKind::Content));
                continue;
            }
        };
        let kind = file.kind;
        result.insert(path.clone(), TreeFile { kind, id });
        merged.push(path.clone());
    }
    for (file, nested) in file_directory_collisions(&result) {
        conflicts.push((file, ConflictKind::FileDirectory));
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
            .map(|(p, f)| (p, blob_text(repo, &f.id).unwrap().unwrap()))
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

    #[test]
    fn trivial_matches_the_model() {
        let (_d, repo) = store();
        let a = repo.write_blob(b"a".to_vec()).unwrap();
        let b = repo.write_blob(b"b".to_vec()).unwrap();
        let c = repo.write_blob(b"c".to_vec()).unwrap();
        // Nobody changed it; both changed it the same way; one side changed it.
        assert_eq!(trivial(Some(&a), Some(&a), Some(&a)), Some(Some(&a)));
        assert_eq!(trivial(Some(&a), Some(&b), Some(&b)), Some(Some(&b)));
        assert_eq!(trivial(Some(&a), Some(&b), Some(&a)), Some(Some(&b)));
        assert_eq!(trivial(Some(&a), Some(&a), Some(&c)), Some(Some(&c)));
        assert_eq!(trivial(Some(&a), Some(&a), None), Some(None));
        assert_eq!(trivial(None, None, Some(&c)), Some(Some(&c)));
        // Both changed it differently: a driver must decide.
        assert_eq!(trivial(Some(&a), Some(&b), Some(&c)), None);
        assert_eq!(trivial(Some(&a), None, Some(&c)), None);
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
