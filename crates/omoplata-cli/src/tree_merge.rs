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
//! * a file in the result at a path another result path uses as a directory
//!   (one side added `x`, the other `x/y`) is a conflict: no tree can hold
//!   both, and building one would silently drop a side.
//!
//! The merge writes blobs and trees for its result but no ref; the caller
//! decides whether to land it.

use std::collections::{BTreeMap, BTreeSet};

use omoplata_algebra::FileTerm;
use omoplata_drivers::Verdict;
use omoplata_store::{EntryKind, ObjectId, Repository};
use omoplata_work::{build, flatten, read_term, term_object, TreeFile};

/// Why a path could not be merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConflictKind {
    /// Both sides changed the content and the gated merge conflicts.
    Content,
    /// One side deleted the path and the other changed it.
    ModifyDelete,
    /// Both sides added or changed a file that is not UTF-8 text.
    Binary,
    /// One side has a file where the other has a directory of the same name.
    FileDirectory,
}

impl ConflictKind {
    pub(crate) const fn as_str(&self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::ModifyDelete => "modify/delete",
            Self::Binary => "binary",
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

/// `(file, path under it)` for every file in `files` that another path uses
/// as a directory. Only the first nested path is named per file.
fn file_directory_collisions(files: &BTreeMap<String, TreeFile>) -> Vec<(String, String)> {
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

/// The text of a side, empty when the side lacks the path. `None` for a file
/// that is not UTF-8.
fn term(repo: &Repository, file: Option<&TreeFile>) -> anyhow::Result<Option<FileTerm>> {
    file.map_or_else(
        || Ok(Some(FileTerm::from_text(""))),
        |f| Ok(read_term(repo, f)?),
    )
}

/// Read a git tree's copies of files that `ours` holds conflicts in.
///
/// Git carries a conflict only as the marker text the bridge exported. For
/// each path conflicted in `ours`, the git file is read as an edit of that
/// text ([`FileTerm::reread`]), so a conflict git left alone is still a
/// conflict and one git resolved is resolved. Paths whose markers no longer
/// form blocks are returned separately, their content untouched.
fn adopt_conflicts(
    repo: &Repository,
    ours: &BTreeMap<String, TreeFile>,
    git: &mut BTreeMap<String, TreeFile>,
) -> anyhow::Result<Vec<String>> {
    let mut broken = Vec::new();
    for (path, held) in ours.iter().filter(|(_, f)| f.kind == EntryKind::Conflict) {
        let Some(file) = git.get_mut(path).filter(|f| f.kind == EntryKind::Blob) else {
            continue;
        };
        let (Some(held), Some(text)) = (read_term(repo, held)?, read_term(repo, file)?) else {
            continue;
        };
        match held.reread(&text.render()) {
            Ok(term) => {
                let (kind, object) = term_object(term);
                *file = TreeFile {
                    kind,
                    id: repo.write_object(&object)?,
                };
            }
            Err(_) => broken.push(path.clone()),
        }
    }
    Ok(broken)
}

/// The imported `git` tree as trunk content succeeding `ours`: conflicts that
/// `ours` carries and git did not resolve stay conflicts.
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
    let ours = flatten(repo, ours)?;
    if !ours.values().any(|f| f.kind == EntryKind::Conflict) {
        return Ok(git.clone());
    }
    let mut files = flatten(repo, git)?;
    let broken = adopt_conflicts(repo, &ours, &mut files)?;
    anyhow::ensure!(
        broken.is_empty(),
        "git holds conflicts that were resolved only in part (their markers no longer form \
         blocks): {}; finish resolving them in git and import again",
        broken.join(", ")
    );
    Ok(build(repo, &files)?)
}

/// The per-path decision for content that does not need a driver, or `None`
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
    ours: &ObjectId,
    theirs: &ObjectId,
) -> anyhow::Result<TreeMerge> {
    let mut base = flatten(repo, base)?;
    let ours = flatten(repo, ours)?;
    let mut theirs = flatten(repo, theirs)?;
    // Both came from git. A base that cannot be read as the conflict ours
    // holds is older than it, and merges as the text it is.
    adopt_conflicts(repo, &ours, &mut base)?;
    let half_resolved = adopt_conflicts(repo, &ours, &mut theirs)?;
    let paths: BTreeSet<&String> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();

    let mut result = BTreeMap::new();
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
        if let Some(pick) = trivial(b, o, t) {
            if pick != o {
                from_theirs.push(path.clone());
            }
            if let Some(id) = pick {
                result.insert(path.clone(), id.clone());
            }
            continue;
        }
        if o.is_none() || t.is_none() {
            conflicts.push((path.clone(), ConflictKind::ModifyDelete));
            continue;
        }
        let (Some(bt), Some(ot), Some(tt)) = (term(repo, b)?, term(repo, o)?, term(repo, t)?)
        else {
            conflicts.push((path.clone(), ConflictKind::Binary));
            continue;
        };
        let gated = omoplata_drivers::merge_terms(path, &bt, &ot, &tt)?;
        if let Verdict::Replaced { reason } | Verdict::Downgraded { reason } = &gated.verdict {
            eprintln!(
                "kernel: {path}: {} proposal not admitted ({reason})",
                gated.proposer
            );
        }
        if gated.fresh == 0 {
            let (kind, object) = term_object(gated.merged);
            let id = repo.write_object(&object)?;
            result.insert(path.clone(), TreeFile { kind, id });
            merged.push(path.clone());
        } else {
            conflicts.push((path.clone(), ConflictKind::Content));
        }
    }
    for (file, nested) in file_directory_collisions(&result) {
        conflicts.push((file, ConflictKind::FileDirectory));
        conflicts.push((nested, ConflictKind::FileDirectory));
    }
    conflicts.sort_by(|a, b| a.0.cmp(&b.0));
    conflicts.dedup();
    let tree = if conflicts.is_empty() {
        Some(build(repo, &result)?)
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
    use super::*;

    fn store() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        (dir, repo)
    }

    fn tree(repo: &Repository, files: &[(&str, &[u8])]) -> ObjectId {
        let flat = files
            .iter()
            .map(|(p, b)| {
                let id = repo.write_blob(b.to_vec()).unwrap();
                let kind = EntryKind::Blob;
                ((*p).to_owned(), TreeFile { kind, id })
            })
            .collect();
        build(repo, &flat).unwrap()
    }

    fn contents(repo: &Repository, id: &ObjectId) -> BTreeMap<String, String> {
        flatten(repo, id)
            .unwrap()
            .into_iter()
            .map(|(p, b)| (p, term(repo, Some(&b)).unwrap().unwrap().render()))
            .collect()
    }

    #[test]
    fn flatten_and_build_round_trip_nested_paths() {
        let (_d, repo) = store();
        let id = tree(
            &repo,
            &[("a.rs", b"a"), ("lib/b.rs", b"b"), ("lib/x/c", b"c")],
        );
        let flat = flatten(&repo, &id).unwrap();
        assert_eq!(
            flat.keys().map(String::as_str).collect::<Vec<_>>(),
            ["a.rs", "lib/b.rs", "lib/x/c"]
        );
        assert_eq!(
            build(&repo, &flat).unwrap(),
            id,
            "build is flatten's inverse"
        );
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
        let mut flat = flatten(&repo, &ours).unwrap();
        flat.extend(flatten(&repo, &theirs).unwrap());
        assert!(build(&repo, &flat).is_err());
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
        let files = [
            ("a.txt".to_owned(), conflicted),
            ("b.txt".to_owned(), text("b\n")),
        ];
        let ours = omoplata_work::write_terms(repo, &files.into()).unwrap();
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
}
