//! Ignore rules in workspace snapshots and checkouts (ADR-0030). The invariant
//! names U1-U6 refer to `verus/omoplata_ignore_model.rs`.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use omoplata_identity::CommitId;
use omoplata_store::{Object, ObjectId, Repository};
use omoplata_work::{checkout, is_dirty, materialize, snapshot, snapshot_workspace, WorkError};
use proptest::prelude::*;
use tempfile::TempDir;

type Files = BTreeMap<String, String>;

struct Fixture {
    dir: TempDir,
    repo: Repository,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        std::fs::create_dir(dir.path().join("wc")).unwrap();
        Self { dir, repo }
    }

    fn wc(&self) -> std::path::PathBuf {
        self.dir.path().join("wc")
    }

    fn write(&self, rel: &str, content: &str) {
        write(&self.wc(), rel, content);
    }

    /// Snapshot the working copy of a change whose tip is `tracked`.
    fn snap(&self, tracked: Option<&CommitId>) -> CommitId {
        tip_of(&snapshot_workspace(&self.repo, &self.wc(), tracked).unwrap())
    }

    /// Snapshot everything on disk, ignored or not.
    fn snap_all(&self) -> CommitId {
        tip_of(&snapshot(&self.repo, &self.wc()).unwrap())
    }

    /// The files of a tree with their content; an empty directory is `dir/`.
    fn files(&self, tip: &CommitId) -> Files {
        let mut out = Files::new();
        self.walk(&oid(tip), "", &mut out);
        out
    }

    fn walk(&self, id: &ObjectId, at: &str, out: &mut Files) {
        match self.repo.read_object(id).unwrap() {
            Object::Blob(b) => {
                let text = String::from_utf8_lossy(b.bytes()).into_owned();
                out.insert(at.to_owned(), text);
            }
            Object::Conflict(file) => {
                out.insert(at.to_owned(), file.render());
            }
            Object::Tree(t) => {
                if t.entries().is_empty() && !at.is_empty() {
                    out.insert(format!("{at}/"), String::new());
                }
                let sep = if at.is_empty() { "" } else { "/" };
                for e in t.entries() {
                    self.walk(&e.id, &format!("{at}{sep}{}", e.name), out);
                }
            }
        }
    }

    fn paths(&self, tip: &CommitId) -> Vec<String> {
        self.files(tip).into_keys().collect()
    }

    fn checkout(&self, target: &CommitId, tracked: &CommitId) {
        checkout(&self.repo, &oid(target), &self.wc(), Some(tracked)).unwrap();
    }

    fn dirty(&self, tip: &CommitId) -> bool {
        is_dirty(&self.repo, &self.wc(), Some(tip)).unwrap().0
    }
}

fn tip_of(id: &ObjectId) -> CommitId {
    CommitId::new(id.to_string())
}

fn oid(tip: &CommitId) -> ObjectId {
    tip.as_str().parse().unwrap()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[test]
fn u1_ignored_untracked_files_are_left_out() {
    let f = Fixture::new();
    f.write(".gitignore", "target\n*.pdb\n");
    f.write("a.rs", "a");
    f.write("a.pdb", "x");
    f.write("target/debug/omo", "x");
    f.write("crates/x/target/y", "x");
    f.write("crates/x/lib.rs", "b");
    assert_eq!(
        f.paths(&f.snap(None)),
        [".gitignore", "a.rs", "crates/x/lib.rs"]
    );
}

#[test]
fn u2_tracked_files_stay_tracked_when_ignored() {
    let f = Fixture::new();
    f.write("gen/deep/a", "1");
    f.write("b.log", "1");
    let tip = f.snap(None);

    f.write(".gitignore", "gen/\n*.log\n");
    f.write("gen/deep/a", "2");
    f.write("gen/deep/new", "x");
    f.write("c.log", "x");
    let tip = f.snap(Some(&tip));
    assert_eq!(f.paths(&tip), [".gitignore", "b.log", "gen/deep/a"]);
    assert_eq!(f.files(&tip)["gen/deep/a"], "2");
}

#[test]
fn deleting_a_tracked_ignored_file_untracks_it() {
    let f = Fixture::new();
    f.write("target/a", "1");
    f.write("keep", "k");
    let tip = f.snap(None);
    f.write(".gitignore", "target\n");
    f.write("target/b", "ignored");
    std::fs::remove_file(f.wc().join("target/a")).unwrap();
    let tip = f.snap(Some(&tip));
    assert_eq!(f.paths(&tip), [".gitignore", "keep"]);

    f.write("target/a", "1");
    assert!(!f.dirty(&tip));
}

#[test]
fn a_nested_ignore_file_overrides_the_one_above() {
    let f = Fixture::new();
    f.write(".gitignore", "*.log\nbuild/\n");
    f.write("sub/.gitignore", "!keep.log\n/only-here\n");
    f.write("sub/keep.log", "x");
    f.write("sub/other.log", "x");
    f.write("sub/only-here", "x");
    f.write("only-here", "x");
    // A pattern cannot re-include a file whose directory is excluded.
    f.write("build/.gitignore", "!*\n");
    f.write("build/out", "x");
    assert_eq!(
        f.paths(&f.snap(None)),
        [".gitignore", "only-here", "sub/.gitignore", "sub/keep.log"]
    );
}

#[test]
fn a_kind_change_does_not_inherit_tracking() {
    let f = Fixture::new();
    f.write("out/a", "1");
    let tip = f.snap(None);
    std::fs::remove_dir_all(f.wc().join("out")).unwrap();
    f.write("out", "now a file");
    f.write(".gitignore", "out\n");
    assert_eq!(f.paths(&f.snap(Some(&tip))), [".gitignore"]);
}

#[test]
fn directories_are_dropped_only_when_their_content_was_withheld() {
    let f = Fixture::new();
    f.write(".gitignore", "target\n");
    f.write("a/b/target/x", "x");
    std::fs::create_dir_all(f.wc().join("empty")).unwrap();
    assert_eq!(f.paths(&f.snap(None)), [".gitignore", "empty/"]);

    // A change that tracks an ignored empty directory keeps it.
    let g = Fixture::new();
    std::fs::create_dir_all(g.wc().join("target")).unwrap();
    let tip = g.snap(None);
    g.write(".gitignore", "target\n");
    assert_eq!(g.paths(&g.snap(Some(&tip))), [".gitignore", "target/"]);
}

#[test]
fn odd_ignore_files_are_tolerated() {
    let f = Fixture::new();
    // A byte-order mark, CRLF, a comment, a pattern that is not a valid glob,
    // and a byte that is not UTF-8.
    std::fs::write(
        f.wc().join(".gitignore"),
        b"\xef\xbb\xbf*.o\r\n# note\r\na{b\r\n\xff\r\n/dist\r\n",
    )
    .unwrap();
    f.write("a.o", "x");
    f.write("dist", "x");
    f.write("keep", "x");
    f.write("sub/.gitignore/file", "a directory, not an ignore file");
    assert_eq!(
        f.paths(&f.snap(None)),
        [".gitignore", "keep", "sub/.gitignore/file"]
    );
}

#[test]
fn plain_snapshot_and_materialize_do_not_read_ignore_files() {
    // Reconciled and resolved trees go through these: a tracked file that a
    // rule ignores must survive a landing.
    let f = Fixture::new();
    f.write(".gitignore", "gen\n");
    let without = f.snap_all();
    f.write("gen/a", "x");
    assert_eq!(f.paths(&f.snap_all()), [".gitignore", "gen/a"]);

    materialize(&f.repo, &oid(&without), &f.wc()).unwrap();
    assert!(!f.wc().join("gen").exists());
}

#[test]
fn tips_and_targets_that_are_not_trees() {
    let f = Fixture::new();
    f.write("a", "x");
    let bad = CommitId::new("nonsense");
    assert!(matches!(
        snapshot_workspace(&f.repo, &f.wc(), Some(&bad)),
        Err(WorkError::Content(_))
    ));
    // A text-document change tracks no paths, and cannot be checked out.
    let blob = Object::Blob(omoplata_store::Blob::new(b"doc".to_vec()));
    let blob = f.repo.write_object(&blob).unwrap();
    let tip = f.snap(Some(&tip_of(&blob)));
    assert_eq!(f.paths(&tip), ["a"]);

    // A bad target leaves the working copy alone.
    let missing: ObjectId = format!("sha256:{}", "0".repeat(64)).parse().unwrap();
    for target in [missing, blob] {
        assert!(checkout(&f.repo, &target, &f.wc(), Some(&tip)).is_err());
        assert!(f.wc().join("a").exists());
    }
}

#[test]
fn u5_checkout_keeps_ignored_files_and_removes_recorded_ones() {
    let f = Fixture::new();
    f.write(".gitignore", "target\n.env\n");
    let new = f.snap(None);
    f.write("old.rs", "old");
    f.write("sub/old.rs", "old");
    let old = f.snap(Some(&new));

    f.write(".env", "secret");
    f.write("sub/target/x", "built");
    f.write("vendored/.git/HEAD", "ref");
    f.checkout(&new, &old);
    assert!(!f.wc().join("old.rs").exists());
    assert!(!f.wc().join("sub/old.rs").exists());
    for kept in [".env", "sub/target/x", "vendored/.git/HEAD"] {
        assert!(f.wc().join(kept).exists(), "{kept}");
    }
    assert!(!f.dirty(&new));
}

#[test]
fn a_target_path_replaces_an_ignored_leftover() {
    let f = Fixture::new();
    f.write("out", "tracked file");
    f.write("lib/a", "tracked dir");
    let target = f.snap(None);

    std::fs::remove_file(f.wc().join("out")).unwrap();
    std::fs::remove_dir_all(f.wc().join("lib")).unwrap();
    f.write(".gitignore", "out\nlib\n");
    let tip = f.snap(Some(&target));
    f.write("out/x", "ignored dir");
    f.write("lib", "ignored file");
    f.checkout(&target, &tip);
    assert!(!f.dirty(&target));
}

#[cfg(unix)]
#[test]
fn checkout_does_not_write_through_a_leftover_symlink() {
    let f = Fixture::new();
    let outside = f.dir.path().join("outside");
    std::fs::write(&outside, "precious").unwrap();
    f.write("conf", "tracked");
    let target = f.snap(None);
    std::fs::remove_file(f.wc().join("conf")).unwrap();
    f.write(".gitignore", "conf\n");
    let tip = f.snap(Some(&target));
    std::os::unix::fs::symlink(&outside, f.wc().join("conf")).unwrap();
    f.checkout(&target, &tip);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "precious");
    let conf = std::fs::read_to_string(f.wc().join("conf")).unwrap();
    assert_eq!(conf, "tracked");
}

/// File paths over a small alphabet, so patterns often hit and names nest.
fn arb_files() -> impl Strategy<Value = Files> {
    let part = prop::sample::select(vec!["a", "b", "target", "x.log"]);
    let path = prop::collection::vec(part, 1..4).prop_map(|p| p.join("/"));
    prop::collection::btree_map(path, "[a-z]{1,3}", 1..8)
}

fn arb_patterns() -> impl Strategy<Value = String> {
    let line = prop::sample::select(vec![
        "target", "target/", "/target", "*.log", "!x.log", "a/b", "a/**", "!a/b", "**/b/", "b/*",
        "!target", "/*", "!/a", "# c", "", "x.lo?", "[ab]", "a/*/b",
    ]);
    prop::collection::vec(line, 0..4).prop_map(|l| l.join("\n"))
}

/// Write each file that does not clash with one already there.
fn write_all(dir: &Path, files: &Files) {
    for (rel, content) in files {
        let path = dir.join(rel);
        if std::fs::create_dir_all(path.parent().unwrap()).is_ok() && !path.is_dir() {
            std::fs::write(path, content).unwrap();
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "core.excludesFile=", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// U1-U3 against git itself: with the same files tracked beforehand, a
    /// snapshot records exactly what `git add -A` leaves in the index.
    #[test]
    fn snapshot_records_what_git_add_all_would(
        before in arb_files(),
        after in arb_files(),
        root_rules in arb_patterns(),
        nested_rules in arb_patterns(),
    ) {
        let f = Fixture::new();
        let wc = f.wc();
        git(&wc, &["init", "-q"]);
        write_all(&wc, &before);
        git(&wc, &["add", "-A", "-f"]);
        let tip = f.snap(None);

        write_all(&wc, &after);
        f.write(".gitignore", &root_rules);
        if wc.join("a").is_dir() {
            f.write("a/.gitignore", &nested_rules);
        }
        git(&wc, &["add", "-A"]);
        let index: Vec<String> = git(&wc, &["ls-files"]).lines().map(str::to_owned).collect();
        prop_assert_eq!(f.paths(&f.snap(Some(&tip))), index);
    }

    /// U5 and U6: a checkout loses no unrecorded file unless the target needs
    /// its path, holds the target exactly, and leaves a clean working copy.
    #[test]
    fn checkout_is_clean_and_loses_nothing_unrecorded(
        target in arb_files(),
        current in arb_files(),
        extra in arb_files(),
        rules in arb_patterns(),
    ) {
        let f = Fixture::new();
        let wc = f.wc();
        // The same rules on both sides, so leftovers stay ignored.
        f.write(".gitignore", &rules);
        write_all(&wc, &target);
        let target = f.snap_all();
        std::fs::remove_dir_all(&wc).unwrap();
        f.write(".gitignore", &rules);
        write_all(&wc, &current);
        let tip = f.snap(None);
        write_all(&wc, &extra);

        let recorded = f.files(&f.snap(Some(&tip)));
        let on_disk = f.files(&f.snap_all());
        f.checkout(&target, &tip);

        let wanted = f.files(&target);
        let now = f.files(&f.snap_all());
        for (path, content) in &wanted {
            prop_assert_eq!(now.get(path), Some(content));
        }
        let needed = |p: &str| wanted.keys().any(|w| {
            w == p || w.starts_with(&format!("{p}/")) || p.starts_with(&format!("{w}/"))
        });
        for (path, content) in &on_disk {
            if !recorded.contains_key(path) && !needed(path) {
                prop_assert_eq!(now.get(path), Some(content), "lost {}", path);
            }
        }
        prop_assert!(!f.dirty(&target), "dirty after checkout: {:?}", now);
    }
}
