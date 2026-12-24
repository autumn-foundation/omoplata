//! Stacks of changes (ADR-0035): several changes in one workspace, edited,
//! rearranged, landed and undone.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};
use tempfile::{tempdir, TempDir};

/// Six lines apart, so edits to different functions never touch.
const LIB: &str = "\
fn one() -> u32 {
    let n = 1;
    n
}

fn two() -> u32 {
    let n = 2;
    n
}

fn three() -> u32 {
    let n = 3;
    n
}
";

/// A repository whose trunk holds `lib.rs`, `notes.txt` and `old.txt`, and a
/// workspace `w` started from it.
struct Fixture {
    dir: TempDir,
    wc: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let wc = dir.path().join("w");
        let fix = Self { dir, wc };
        omo().arg("init").arg(fix.root()).assert().success();
        let base = fix.root().join("base");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("lib.rs"), LIB).unwrap();
        std::fs::write(base.join("notes.txt"), "a\nb\nc\nd\ne\n").unwrap();
        std::fs::write(base.join("old.txt"), "old\n").unwrap();
        fix.ok(&["workspace", "add", "base", base.to_str().unwrap()]);
        fix.land("base", &["ws/base"]);
        fix.ok(&[
            "workspace",
            "add",
            "w",
            fix.wc.to_str().unwrap(),
            "--from",
            "trunk",
        ]);
        fix
    }

    /// Three changes, `ws/w` below `b` below `c`, each editing the function of
    /// its number.
    fn stacked() -> Self {
        let fix = Self::new();
        fix.edit("lib.rs", "n = 1;", "n = 10;");
        fix.w(&["new", "b"]);
        fix.edit("lib.rs", "n = 2;", "n = 20;");
        fix.w(&["new", "c"]);
        fix.edit("lib.rs", "n = 3;", "n = 30;");
        fix.w(&["stack"]);
        fix
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn run(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        omo().args(args).arg("--repo").arg(self.root()).assert()
    }

    fn ok(&self, args: &[&str]) -> String {
        text(&self.run(args).success().get_output().stdout)
    }

    /// Run a command on workspace `w`.
    fn w(&self, args: &[&str]) -> String {
        self.ok(&[args, &["--workspace", "w"]].concat())
    }

    /// The error of a command on workspace `w` that must fail and change
    /// nothing.
    fn refused(&self, args: &[&str]) -> String {
        let log = || std::fs::read(self.root().join(".omoplata/oplog.jsonl")).unwrap();
        let (before, files) = (log(), self.files());
        let run = self.run(&[args, &["--workspace", "w"]].concat());
        let err = text(&run.code(2).get_output().stderr);
        assert_eq!(log(), before, "{args:?} recorded something");
        assert_eq!(self.files(), files);
        err
    }

    fn land(&self, id: &str, changes: &[&str]) -> String {
        self.ok(&[&["submit", id, "--title", id][..], changes].concat());
        let run = self.run(&["land", id]).success();
        text(&run.get_output().stderr)
    }

    fn write(&self, name: &str, content: &str) {
        std::fs::write(self.wc.join(name), content).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.wc.join(name)).unwrap()
    }

    fn edit(&self, name: &str, from: &str, to: &str) {
        let old = self.read(name);
        assert!(old.contains(from), "{name} has no {from:?}:\n{old}");
        self.write(name, &old.replacen(from, to, 1));
    }

    fn files(&self) -> Vec<(String, String)> {
        files_in(&self.wc)
    }

    /// The stack line, such as `ws/w, b, c`.
    fn stack(&self) -> String {
        let out = self.w(&["stack"]);
        let line = out.lines().find(|l| l.contains("stack changes")).unwrap();
        line.trim()
            .trim_start_matches("stack changes: [")
            .trim_end_matches(']')
            .to_owned()
    }

    fn current(&self) -> String {
        let out = self.w(&["stack"]);
        let (_, rest) = out.split_once("(change: ").unwrap();
        rest.split_once(')').unwrap().0.to_owned()
    }

    /// The added and removed lines `omo show` prints for `change`.
    fn diff(&self, change: &str) -> Vec<String> {
        let out = self.ok(&["show", change]);
        let is_edit = |l: &&str| {
            (l.starts_with('+') || l.starts_with('-'))
                && !l.starts_with("+++")
                && !l.starts_with("---")
        };
        out.lines()
            .filter(is_edit)
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    /// Trunk's files, as a new workspace gets them.
    fn trunk(&self) -> Vec<(String, String)> {
        let out = tempdir().unwrap();
        let dir = out.path().join("probe");
        let path = dir.to_str().unwrap();
        self.ok(&["workspace", "add", "probe", path, "--from", "trunk"]);
        self.ok(&["workspace", "remove", "probe"]);
        files_in(&dir)
    }

    fn last_seq(&self) -> u64 {
        let log = self.ok(&["op", "log"]);
        let first = log.lines().next().unwrap();
        first[1..].split(' ').next().unwrap().parse().unwrap()
    }

    fn refs(&self) -> String {
        self.ok(&["ref", "list"])
    }
}

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn files_in(dir: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .map(|e| {
            let content = std::fs::read_to_string(e.path()).unwrap();
            (e.file_name().into_string().unwrap(), content)
        })
        .collect();
    out.sort();
    out
}

/// The phase 2 gate: a three-change stack is edited in the middle, reordered,
/// submitted and landed, and undoing step by step visits every earlier state.
#[test]
fn a_stack_is_edited_reordered_landed_and_every_step_undone() {
    let fix = Fixture::stacked();
    let state = || (fix.last_seq(), fix.refs(), fix.files(), fix.ok(&["log"]));
    let mut states = vec![state()];

    fix.w(&["switch", "b"]);
    fix.edit("lib.rs", "n = 20;", "n = 200;");
    fix.w(&["stack"]);
    fix.w(&["switch", "c"]);
    assert_eq!(
        fix.read("lib.rs"),
        LIB.replace("n = 1;", "n = 10;")
            .replace("n = 2;", "n = 200;")
            .replace("n = 3;", "n = 30;")
    );
    states.push(state());

    let files = fix.files();
    fix.w(&["reorder", "0"]);
    assert_eq!(fix.stack(), "b, ws/w, c");
    assert_eq!(fix.files(), files);
    assert_eq!(fix.diff("b"), ["- let n = 2;", "+ let n = 200;"]);
    assert_eq!(fix.diff("ws/w"), ["- let n = 1;", "+ let n = 10;"]);
    assert_eq!(fix.diff("c"), ["- let n = 3;", "+ let n = 30;"]);
    states.push(state());

    // Named in any order, they land bottom first.
    fix.land("s", &["c", "ws/w", "b"]);
    assert_eq!(fix.trunk(), files);
    assert!(fix.ok(&["log"]).contains("\"s\"  [b, ws/w, c]"));

    // The trunk probe above recorded its own start, so go by number.
    for (seq, refs, files, log) in states.iter().rev() {
        fix.ok(&["op", "undo", "--to", &seq.to_string()]);
        assert_eq!(&fix.refs(), refs);
        assert_eq!(&fix.files(), files);
        assert_eq!(&fix.ok(&["log"]), log);
    }
}

#[test]
fn undo_takes_a_landing_back_whole() {
    let fix = Fixture::stacked();
    let before = fix.refs();
    fix.land("s", &["ws/w", "b", "c"]);
    let out = fix.ok(&["op", "undo"]);
    assert_eq!(fix.refs(), before, "{out}");
    // And an undo is undone the same way.
    fix.ok(&["op", "undo"]);
    assert!(fix.refs().contains("public/trunk/b"));
}

#[test]
fn undoing_a_verb_keeps_the_edits_it_recorded_first() {
    let fix = Fixture::stacked();
    fix.edit("lib.rs", "n = 30;", "n = 300;");
    fix.w(&["new", "d"]);
    let out = fix.ok(&["op", "undo"]);
    assert!(out.contains("workspace w: d -> c"), "{out}");
    assert!(fix.read("lib.rs").contains("n = 300;"));
    assert_eq!(fix.current(), "c");
    assert!(fix.diff("c").contains(&"+ let n = 300;".to_owned()));
}

#[test]
fn undo_carries_edits_that_are_not_in_a_snapshot() {
    let fix = Fixture::stacked();
    fix.edit("lib.rs", "n = 30;", "n = 300;");
    fix.w(&["stack"]);
    fix.write("notes.txt", "mine\n");
    fix.ok(&["op", "undo"]);
    assert!(fix.read("lib.rs").contains("n = 30;"));
    assert_eq!(fix.read("notes.txt"), "mine\n");
}

#[test]
fn undo_is_refused_when_unrecorded_edits_would_conflict() {
    let fix = Fixture::stacked();
    fix.edit("notes.txt", "a\n", "recorded\n");
    fix.w(&["stack"]);
    fix.edit("notes.txt", "recorded\n", "unrecorded\n");
    let refs = fix.refs();
    fix.run(&["op", "undo"])
        .code(2)
        .stderr(predicate::str::contains("nothing was undone"));
    assert_eq!(fix.refs(), refs);
    assert!(fix.read("notes.txt").starts_with("unrecorded"));
}

/// Going back to an operation that was itself undone takes the later one away
/// and brings the earlier one back. The workspace follows both.
#[test]
fn undo_to_an_undone_operation_moves_the_workspace_there() {
    let fix = Fixture::new();
    fix.w(&["new", "b"]);
    let seq = fix.last_seq().to_string();
    fix.ok(&["op", "undo"]);
    fix.w(&["new", "c"]);
    let out = fix.ok(&["op", "undo", "--to", &seq]);
    assert!(out.contains("workspace w: c -> b"), "{out}");
    assert_eq!(fix.current(), "b");
    fix.ok(&["op", "undo"]);
    assert_eq!(fix.current(), "c");
}

/// Undoing an undo can bring a stack back around a change that another workspace
/// has switched to since.
#[test]
fn an_undo_that_gives_a_stack_two_editors_is_refused() {
    let fix = Fixture::new();
    let v = fix.root().join("v");
    let path = v.to_str().unwrap();
    fix.ok(&["workspace", "add", "v", path, "--from", "trunk"]);
    fix.w(&["new", "b"]);
    fix.ok(&["op", "undo"]);
    fix.ok(&["switch", "ws/w", "--workspace", "v"]);
    let state = || (fix.ok(&["op", "log"]), fix.ok(&["workspace", "list"]));
    let before = state();
    fix.run(&["op", "undo"])
        .code(2)
        .stderr(predicate::str::contains("workspaces v and w"))
        .stderr(predicate::str::contains("nothing was undone"));
    assert_eq!(state(), before);

    // What the message says to do works.
    fix.ok(&["switch", "ws/v", "--workspace", "v"]);
    fix.ok(&["op", "undo"]);
    assert_eq!(fix.stack(), "ws/w, b");
    assert_eq!(fix.current(), "b");
}

/// A change made under the name of an undone one starts where its own stack did.
#[test]
fn a_reused_change_name_starts_over() {
    let fix = Fixture::new();
    fix.w(&["new", "b"]);
    fix.ok(&["op", "undo"]);
    let base = fix.root().join("base");
    std::fs::write(base.join("extra.txt"), "newer trunk\n").unwrap();
    fix.ok(&["stack", "--workspace", "base"]);
    fix.land("base2", &["ws/base"]);
    fix.ok(&["workspace", "remove", "w"]);
    std::fs::remove_dir_all(&fix.wc).unwrap();
    let path = fix.wc.to_str().unwrap();
    fix.ok(&["workspace", "add", "w", path, "--from", "trunk"]);
    fix.edit("notes.txt", "a\n", "A\n");
    fix.w(&["new", "b"]);
    fix.edit("notes.txt", "e\n", "E\n");
    fix.w(&["stack"]);
    fix.w(&["reorder", "0"]);
    assert_eq!(fix.diff("b"), ["-e", "+E"]);

    // Trunk drops the file, and landing `b` does not bring it back.
    std::fs::remove_file(base.join("extra.txt")).unwrap();
    fix.ok(&["stack", "--workspace", "base"]);
    fix.land("base3", &["ws/base"]);
    fix.land("s", &["b"]);
    let trunk = fix.trunk();
    assert!(
        trunk.iter().all(|(name, _)| name != "extra.txt"),
        "{trunk:?}"
    );
    assert!(
        trunk.iter().any(|(_, text)| text == "a\nb\nc\nd\nE\n"),
        "{trunk:?}"
    );
}

#[test]
fn undo_to_an_unknown_operation_is_an_error() {
    let fix = Fixture::new();
    fix.run(&["op", "undo", "--to", "999"]).code(2);
    let last = fix.last_seq().to_string();
    let out = fix.ok(&["op", "undo", "--to", &last]);
    assert!(out.contains("nothing to undo"), "{out}");
}

/// A lower edit that conflicts with a higher one is carried as a value, and
/// taking the edit back takes the conflict away: the higher change is replayed
/// from what its author wrote, not from the conflicted copy.
#[test]
fn a_conflicting_amend_is_carried_and_heals() {
    let fix = Fixture::new();
    fix.edit("notes.txt", "b\n", "lower\n");
    fix.w(&["new", "top"]);
    fix.edit("notes.txt", "lower\n", "upper\n");
    fix.w(&["stack"]);
    let top = fix.files();

    fix.w(&["switch", "ws/w"]);
    fix.edit("notes.txt", "lower\n", "changed\n");
    let run = fix.run(&["stack", "--workspace", "w"]).success();
    let err = text(&run.get_output().stderr);
    assert!(
        err.contains("rebased top, now carrying 1 conflict value(s)"),
        "{err}"
    );
    assert!(fix
        .w(&["stack"])
        .contains("top  draft, 1 conflict value(s)"));

    fix.edit("notes.txt", "changed\n", "lower\n");
    fix.w(&["stack"]);
    fix.w(&["switch", "top"]);
    assert_eq!(fix.files(), top);
}

/// A path that cannot hold a conflict value keeps the change above on the
/// version it was made on, says so, and catches up later.
#[test]
fn a_change_that_cannot_be_rebased_waits() {
    let fix = Fixture::new();
    fix.edit("notes.txt", "a\n", "A\n");
    fix.w(&["new", "top"]);
    std::fs::remove_file(fix.wc.join("notes.txt")).unwrap();
    fix.w(&["stack"]);
    fix.w(&["switch", "ws/w"]);
    fix.edit("notes.txt", "e\n", "E\n");
    let run = fix.run(&["stack", "--workspace", "w"]).success();
    let err = text(&run.get_output().stderr);
    assert!(err.contains("top could not be rebased"), "{err}");
    assert!(err.contains("notes.txt (modify/delete)"), "{err}");
    assert_eq!(fix.stack(), "ws/w, top");
    assert_eq!(fix.read("notes.txt"), "A\nb\nc\nd\nE\n");
    assert!(fix.refused(&["new"]).contains("top is not rebased"));

    // What the message says to do works. Then take it back.
    let seq = fix.last_seq().to_string();
    let lower = fix.read("notes.txt");
    fix.w(&["switch", "top"]);
    fix.write("notes.txt", &lower);
    fix.w(&["stack"]);
    fix.w(&["reorder", "0"]);
    fix.ok(&["op", "undo", "--to", &seq]);
    fix.w(&["switch", "ws/w"]);

    fix.edit("notes.txt", "E\n", "e\n");
    fix.write("old.txt", "new\n");
    fix.w(&["stack"]);
    fix.w(&["switch", "top"]);
    assert_eq!(fix.read("old.txt"), "new\n");
    assert!(!fix.wc.join("notes.txt").exists());
}

#[test]
fn new_goes_right_above_the_current_change() {
    let fix = Fixture::stacked();
    fix.w(&["switch", "ws/w"]);
    fix.w(&["new"]);
    assert_eq!(fix.stack(), "ws/w, ws/w.2, b, c");
    assert_eq!(fix.current(), "ws/w.2");
    fix.write("extra.txt", "x\n");
    fix.w(&["stack"]);
    fix.w(&["switch", "c"]);
    assert_eq!(fix.read("extra.txt"), "x\n");
    assert!(fix.read("lib.rs").contains("n = 30;"));
}

#[test]
fn new_works_in_an_empty_workspace() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    let run = |args: &[&str]| omo().args(args).arg("--repo").arg(root).assert().success();
    run(&["workspace", "add", "w", root.join("wc").to_str().unwrap()]);
    run(&["new", "top"]);
    std::fs::write(root.join("wc/a.txt"), "a\n").unwrap();
    run(&["stack"]).stdout(predicate::str::contains("[ws/w, top]"));
    run(&["show"]).stdout(predicate::str::contains("A a.txt"));
}

#[test]
fn new_refuses_unusable_names() {
    let fix = Fixture::stacked();
    for name in [
        "b",
        "ws/w",
        "w",
        "base",
        "ws/x",
        "public/x",
        "remotes/x",
        "a b",
        "",
        "a//b",
        "x@3",
    ] {
        let err = fix.refused(&["new", name]);
        assert!(err.contains("nothing was changed"), "{name:?}: {err}");
    }
    fix.w(&["new", "team/fix-1.2"]);
    assert_eq!(fix.stack(), "ws/w, b, c, team/fix-1.2");
}

/// Absorb routes by definition and by line, leaves what is ambiguous or new,
/// and never alters the working copy.
#[test]
fn absorb_sends_edits_to_the_change_that_last_touched_them() {
    let fix = Fixture::new();
    fix.edit("lib.rs", "n = 1;", "n = 10;");
    fix.edit("notes.txt", "b\n", "B\n");
    fix.w(&["new", "b"]);
    fix.edit("lib.rs", "n = 2;", "n = 20;");
    fix.w(&["new", "c"]);
    fix.w(&["stack"]);

    // Inside `one`, on a line `ws/w` did not write.
    fix.edit("lib.rs", "    n\n", "    n + 1\n");
    fix.edit("lib.rs", "n = 20;", "n = 200;");
    fix.edit("lib.rs", "n = 3;", "n = 30;");
    let lib = fix.read("lib.rs");
    fix.write("lib.rs", &format!("{lib}\nfn four() {{}}\n"));
    fix.edit("notes.txt", "B\n", "BB\n");
    fix.edit("notes.txt", "e\n", "E\n");
    fix.write("fresh.txt", "x\n");
    let files = fix.files();

    let out = fix.w(&["absorb"]);
    for line in [
        "absorbed into ws/w: lib.rs:3 (fn one)",
        "absorbed into ws/w: notes.txt:2",
        "absorbed into b: lib.rs:7 (fn two)",
        "left in c: fresh.txt:1: it is a new file",
        "left in c: lib.rs:12 (fn three): no change below wrote",
        "it adds fn four",
        "left in c: notes.txt:5: no change below wrote",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert_eq!(fix.files(), files);
    assert_eq!(
        fix.diff("ws/w"),
        [
            "- let n = 1;",
            "- n",
            "+ let n = 10;",
            "+ n + 1",
            "-b",
            "+BB"
        ]
    );
    assert_eq!(fix.diff("b"), ["- let n = 2;", "+ let n = 200;"]);

    // The stack reproduces the working copy exactly.
    assert_eq!(fix.stack(), "ws/w, b, c");
    fix.w(&["switch", "b"]);
    fix.w(&["switch", "c"]);
    assert_eq!(fix.files(), files);
}

#[test]
fn absorb_all_takes_recorded_edits_and_named_targets_limit_it() {
    let fix = Fixture::stacked();
    fix.edit("lib.rs", "n = 10;", "n = 100;");
    fix.edit("lib.rs", "n = 20;", "n = 200;");
    fix.w(&["stack"]);
    let err = fix.refused(&["absorb"]);
    assert!(err.contains("Pass --all"), "{err}");

    let out = fix.w(&["absorb", "b", "--all"]);
    assert!(out.contains("absorbed into b: lib.rs:7"), "{out}");
    assert!(
        out.contains("belongs to ws/w, which was not named"),
        "{out}"
    );
    assert!(fix.diff("c").contains(&"+ let n = 100;".to_owned()));
    assert_eq!(fix.diff("b"), ["- let n = 2;", "+ let n = 200;"]);
}

#[test]
fn absorb_refuses_bad_targets_and_the_bottom_change() {
    let fix = Fixture::stacked();
    assert!(fix.refused(&["absorb", "nope"]).contains("no change"));
    assert!(fix.refused(&["absorb", "c"]).contains("not below"));
    fix.w(&["switch", "ws/w"]);
    assert!(fix.refused(&["absorb"]).contains("bottom of its stack"));
}

#[test]
fn absorb_leaves_landed_changes_alone() {
    let fix = Fixture::stacked();
    fix.land("low", &["ws/w"]);
    fix.edit("lib.rs", "n = 10;", "n = 100;");
    let out = fix.w(&["absorb"]);
    assert!(out.contains("ws/w, which has landed"), "{out}");
    assert!(out.contains("nothing was moved"), "{out}");
}

#[test]
fn reorder_of_dependent_edits_carries_a_conflict() {
    let fix = Fixture::new();
    fix.edit("notes.txt", "b\n", "lower\n");
    fix.w(&["new", "top"]);
    fix.edit("notes.txt", "lower\n", "upper\n");
    let files = fix.files();
    fix.run(&["reorder", "0", "--workspace", "w"]).code(3);
    assert_eq!(fix.stack(), "top, ws/w");
    fix.w(&["switch", "ws/w"]);
    assert_eq!(fix.files(), files, "together they do what they did");
    fix.ok(&["op", "undo"]);
    assert_eq!(fix.stack(), "ws/w, top");
    assert_eq!(fix.diff("ws/w"), ["-b", "+lower"]);
    assert_eq!(fix.diff("top"), ["-lower", "+upper"]);
}

/// The exit code reports a new conflict even if another change in the stack
/// carries as many already.
#[test]
fn reorder_reports_each_new_conflict() {
    let fix = Fixture::new();
    fix.edit("notes.txt", "a\n", "a1\n");
    fix.w(&["new", "b"]);
    fix.edit("notes.txt", "a1\n", "a2\n");
    fix.w(&["new", "c"]);
    fix.edit("notes.txt", "e\n", "e1\n");
    fix.w(&["new", "d"]);
    fix.edit("notes.txt", "e1\n", "e2\n");
    fix.run(&["reorder", "2", "--workspace", "w"]).code(3);
    fix.run(&["reorder", "0", "--workspace", "w"]).code(3);
}

#[test]
fn verbs_refuse_what_they_cannot_do() {
    let fix = Fixture::stacked();
    assert!(fix.refused(&["reorder", "2"]).contains("no pair"));
    assert!(fix.refused(&["fold", "ws/w"]).contains("no change below"));
    assert!(fix.refused(&["fold", "nope"]).contains("no change"));
    assert!(fix
        .refused(&["split", "old.txt"])
        .contains("does not touch"));
    assert!(fix
        .refused(&["split", "lib.rs"])
        .contains("nothing to split"));

    fix.land("low", &["ws/w"]);
    assert!(fix.refused(&["reorder", "0"]).contains("has landed"));
    assert!(fix.refused(&["fold", "b"]).contains("has landed"));
    assert!(fix
        .refused(&["split", "lib.rs", "--change", "ws/w"])
        .contains("has landed"));
    fix.w(&["reorder", "1"]);
    assert_eq!(fix.stack(), "ws/w, c, b");
}

#[test]
fn split_and_fold_are_inverses() {
    let fix = Fixture::new();
    fix.edit("lib.rs", "n = 1;", "n = 10;");
    fix.edit("notes.txt", "a\n", "A\n");
    std::fs::remove_file(fix.wc.join("old.txt")).unwrap();
    fix.w(&["stack"]);
    let (files, diff) = (fix.files(), fix.diff("ws/w"));

    fix.w(&["split", "lib.rs", "old.txt", "--name", "rest"]);
    assert_eq!(fix.stack(), "ws/w, rest");
    assert_eq!(fix.current(), "rest");
    assert_eq!(fix.files(), files);
    let lower = fix.ok(&["show", "ws/w"]);
    assert!(lower.contains("D old.txt") && !lower.contains("notes.txt"));
    assert_eq!(fix.diff("rest"), ["-a", "+A"]);

    fix.w(&["fold"]);
    assert_eq!(fix.stack(), "ws/w");
    assert_eq!(fix.current(), "ws/w");
    assert_eq!(fix.files(), files);
    assert_eq!(fix.diff("ws/w"), diff);
    let gone = fix.ok(&["log", "rest"]);
    assert!(gone.contains("folded into: ws/w"), "{gone}");
    fix.run(&["submit", "s", "--title", "s", "rest"])
        .code(2)
        .stderr(predicate::str::contains("was folded into ws/w"));
}

#[test]
fn split_and_fold_below_leave_the_current_change_alone() {
    let fix = Fixture::new();
    fix.edit("lib.rs", "n = 1;", "n = 10;");
    fix.edit("notes.txt", "a\n", "A\n");
    fix.w(&["new", "top"]);
    fix.edit("notes.txt", "e\n", "E\n");
    let files = fix.files();
    fix.w(&["split", "lib.rs", "--change", "w"]);
    assert_eq!(fix.stack(), "ws/w, ws/w.2, top");
    fix.w(&["fold", "ws/w.2"]);
    assert_eq!(fix.stack(), "ws/w, top");
    assert_eq!(fix.current(), "top");
    assert_eq!(fix.files(), files);
}

/// Landing a change from the middle lands its own edits, not those of the
/// changes below it.
#[test]
fn a_change_lands_without_the_ones_below_it() {
    let fix = Fixture::stacked();
    let err = fix.land("mid", &["b"]);
    assert!(err.contains("b lands without ws/w"), "{err}");
    let lib = &fix.trunk()[0].1;
    assert_eq!(*lib, LIB.replace("n = 2;", "n = 20;"));
    let err = fix.land("rest", &["ws/w", "c"]);
    assert!(!err.contains("lands without"), "{err}");
    assert_eq!(fix.trunk(), fix.files());
}

/// The upper change undoes part of the lower one and lands first. Landing the
/// lower one afterwards must not bring that part back.
#[test]
fn landing_a_lower_change_late_keeps_what_the_upper_one_undid() {
    let fix = Fixture::new();
    fix.write("scratch.txt", "x\n");
    fix.edit("notes.txt", "a\n", "A\n");
    fix.edit("notes.txt", "e\n", "E\n");
    fix.w(&["new", "top"]);
    std::fs::remove_file(fix.wc.join("scratch.txt")).unwrap();
    fix.edit("notes.txt", "A\n", "a\n");
    fix.w(&["stack"]);
    fix.land("top", &["top"]);
    fix.land("low", &["ws/w"]);
    assert_eq!(fix.trunk(), fix.files());
    fix.land("again", &["ws/w", "top"]);
    assert_eq!(fix.trunk(), fix.files());
}

/// Landing the upper of two dependent changes first leaves a conflict on trunk.
/// The lower one is what was missing, so landing it settles the conflict.
#[test]
fn landing_the_missing_change_settles_the_conflict() {
    let fix = Fixture::new();
    fix.edit("notes.txt", "b\n", "lower\n");
    fix.w(&["new", "top"]);
    fix.edit("notes.txt", "lower\n", "upper\n");
    fix.w(&["stack"]);
    assert!(fix.land("top", &["top"]).contains("1 conflict value(s)"));
    fix.land("low", &["ws/w"]);
    assert_eq!(fix.trunk(), fix.files());
}

#[test]
fn a_stacked_deletion_lands() {
    let fix = Fixture::new();
    fix.edit("notes.txt", "a\n", "A\n");
    fix.w(&["new", "top"]);
    std::fs::remove_file(fix.wc.join("old.txt")).unwrap();
    fix.w(&["stack"]);
    fix.land("s", &["ws/w", "top"]);
    assert_eq!(fix.trunk(), fix.files());
}

/// Editing a landed lower change and landing it again brings trunk only that
/// edit, and the change above still has nothing new to land.
#[test]
fn landing_again_after_a_lower_edit_brings_only_the_edit() {
    let fix = Fixture::stacked();
    fix.land("s", &["ws/w", "b", "c"]);
    fix.w(&["switch", "ws/w"]);
    fix.edit("lib.rs", "n = 10;", "n = 100;");
    fix.w(&["stack"]);
    fix.w(&["switch", "c"]);
    let before = fix.trunk();
    fix.land("top", &["c"]);
    assert_eq!(fix.trunk(), before, "c itself did not change");
    fix.land("low", &["ws/w"]);
    assert_eq!(fix.trunk(), fix.files());
}

/// Other work that landed in between is kept when a stack lands.
#[test]
fn a_stack_lands_over_other_work() {
    let fix = Fixture::stacked();
    let other = fix.root().join("other");
    let path = other.to_str().unwrap();
    fix.ok(&["workspace", "add", "other", path, "--from", "trunk"]);
    std::fs::write(other.join("notes.txt"), "a\nb\nc\nd\nEE\n").unwrap();
    fix.land("o", &["ws/other"]);
    fix.land("s", &["ws/w", "b", "c"]);
    let trunk = fix.trunk();
    assert_eq!(trunk[0].1, fix.read("lib.rs"));
    assert_eq!(trunk[1].1, "a\nb\nc\nd\nEE\n");
}

/// A conflict in a lower change does not keep a stack out of a strict queue
/// if a higher change in the same landing resolves it.
#[test]
fn a_strict_queue_takes_a_stack_that_resolves_its_own_conflict() {
    let fix = Fixture::new();
    fix.edit("notes.txt", "b\n", "lower\n");
    fix.w(&["new", "mid"]);
    fix.edit("notes.txt", "lower\n", "upper\n");
    fix.w(&["new", "top"]);
    fix.w(&["switch", "ws/w"]);
    fix.edit("notes.txt", "lower\n", "changed\n");
    fix.w(&["stack"]);
    fix.w(&["switch", "top"]);
    fix.write("notes.txt", "a\nresolved\nc\nd\ne\n");
    fix.w(&["stack"]);
    fix.ok(&["queue", "add", "strict"]);
    fix.ok(&["submit", "s", "--title", "s", "ws/w", "mid", "top"]);
    fix.ok(&["land", "s", "--queue", "strict"]);
    fix.ok(&["submit", "m", "--title", "m", "mid"]);
    fix.run(&["land", "m", "--queue", "strict"]).code(2);
}

/// Submitting any change of a stack records what is on disk first, wherever in
/// the stack the workspace is.
#[test]
fn submit_snapshots_the_whole_stack() {
    let fix = Fixture::stacked();
    fix.w(&["switch", "ws/w"]);
    fix.edit("lib.rs", "n = 10;", "n = 100;");
    fix.land("s", &["ws/w", "b", "c"]);
    fix.w(&["switch", "c"]);
    assert!(fix.read("lib.rs").contains("n = 100;"));
    assert_eq!(fix.trunk(), fix.files());
}

#[test]
fn a_stack_has_one_editor() {
    let fix = Fixture::stacked();
    let other = fix.root().join("other");
    let path = other.to_str().unwrap();
    fix.ok(&["workspace", "add", "other", path, "--from", "trunk"]);
    fix.run(&["switch", "b", "--workspace", "other"])
        .code(2)
        .stderr(predicate::str::contains("--from b"));
    let third = fix.root().join("third");
    let path = third.to_str().unwrap();
    fix.ok(&["workspace", "add", "third", path, "--from", "b"]);
    // Adding a workspace under a taken id would start that change over.
    let path = fix.root().join("w2");
    fix.w(&["new"]);
    fix.run(&["workspace", "add", "w.2", path.to_str().unwrap()])
        .code(2);
    assert_eq!(fix.stack(), "ws/w, b, c, ws/w.2");
}

#[test]
fn a_change_two_workspaces_are_on_cannot_be_stacked_on() {
    let fix = Fixture::new();
    let other = fix.root().join("other");
    let path = other.to_str().unwrap();
    fix.ok(&["workspace", "add", "other", path, "--from", "trunk"]);
    fix.ok(&["switch", "ws/w", "--workspace", "other"]);
    let err = fix.refused(&["new"]);
    assert!(err.contains("workspace other"), "{err}");
}

/// A workspace name used again starts over, and does not drag the old stack
/// along.
#[test]
fn a_reused_workspace_name_leaves_the_old_stack() {
    let fix = Fixture::stacked();
    fix.ok(&["workspace", "remove", "w"]);
    let again = fix.root().join("again");
    let path = again.to_str().unwrap();
    fix.ok(&["workspace", "add", "w", path, "--from", "trunk"]);
    assert_eq!(fix.stack(), "ws/w");
    std::fs::write(again.join("old.txt"), "mine\n").unwrap();
    fix.w(&["stack"]);
    assert_eq!(fix.diff("b"), ["- let n = 2;", "+ let n = 20;"]);
    fix.land("s", &["b", "c"]);
    let lib = LIB
        .replace("n = 2;", "n = 20;")
        .replace("n = 3;", "n = 30;");
    assert_eq!(fix.trunk()[0].1, lib);
}

#[test]
fn a_stack_survives_expiry() {
    let fix = Fixture::stacked();
    fix.ok(&["op", "expire", "--keep", "0"]);
    fix.ok(&["gc", "--grace", "0s"]);
    assert_eq!(fix.stack(), "ws/w, b, c");
    assert!(fix.ok(&["log", "b"]).contains("has expired"));
    fix.w(&["switch", "b"]);
    fix.edit("lib.rs", "n = 20;", "n = 200;");
    fix.w(&["stack"]);
    fix.w(&["reorder", "0"]);
    fix.w(&["switch", "c"]);
    fix.land("s", &["ws/w", "b", "c"]);
    assert_eq!(fix.trunk(), fix.files());
}

/// A checkpoint an older `omo` wrote has refs and no graph.
#[test]
fn a_checkpoint_without_a_graph_can_be_stacked_on() {
    let fix = Fixture::new();
    fix.ok(&["op", "expire", "--keep", "0"]);
    let path = fix.root().join(".omoplata/oplog.jsonl");
    let log = std::fs::read_to_string(&path).unwrap();
    let mut line: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
    let checkpoint = line["checkpoint"].as_object_mut().unwrap();
    assert!(checkpoint.remove("graph").is_some());
    std::fs::write(&path, format!("{line}\n")).unwrap();

    let log = fix.ok(&["log"]);
    assert!(log.contains("@ ws/w  draft"), "{log}");
    assert!(log.contains("@ ws/base  landed on trunk"), "{log}");
    fix.w(&["new", "top"]);
    assert_eq!(fix.stack(), "ws/w, top");
}

/// `public/trunk/x` is change `x` on trunk, not a landing of `trunk/x`.
#[test]
fn a_landing_belongs_to_one_change() {
    let fix = Fixture::stacked();
    fix.w(&["new", "x"]);
    fix.w(&["new", "trunk/x"]);
    fix.land("s", &["x"]);
    let stack = fix.w(&["stack"]);
    assert!(stack.contains("  trunk/x  draft"), "{stack}");
    assert!(stack.contains("  x  landed on trunk"), "{stack}");
    fix.w(&["new", "above"]);
    fix.w(&["reorder", "4"]);
}

#[test]
fn log_and_show_read_history() {
    let fix = Fixture::stacked();
    let log = fix.ok(&["log", "--workspace", "w"]);
    let order: Vec<usize> = ["@ c  draft", "  b  draft", "  ws/w  draft", "[ws/base]"]
        .iter()
        .map(|s| log.find(s).unwrap_or_else(|| panic!("no {s:?} in {log}")))
        .collect();
    assert!(order.is_sorted(), "{log}");
    assert!(log.contains("base \"base\""), "{log}");
    // Every workspace, when none is picked.
    assert!(fix.ok(&["log"]).contains("workspace base:"));

    let of_b = fix.ok(&["log", "b"]);
    assert!(of_b.contains("on top of: ws/w") && of_b.contains("below: c"));
    let first = of_b.lines().last().unwrap().trim();
    assert!(first.contains(" new "), "{of_b}");
    let seq = first.split(' ').next().unwrap();
    let old = fix.ok(&["show", &format!("b@{seq}")]);
    assert!(
        old.contains("no changes") && old.contains("replaced"),
        "{old}"
    );
    let limited = fix.ok(&["log", "b", "-n", "1"]);
    assert!(limited.contains("(1 more"), "{limited}");

    let shown = fix.w(&["show"]);
    assert!(shown.contains("change c") && shown.contains("base: change b"));
    for bad in ["nope", "b@999", "b@x"] {
        fix.run(&["show", bad]).code(2);
    }
    // Reading records nothing.
    let last = fix.last_seq();
    fix.ok(&["log"]);
    fix.ok(&["show", "c"]);
    assert_eq!(fix.last_seq(), last);
}

#[test]
fn status_and_diff_compare_with_the_change_below() {
    let fix = Fixture::stacked();
    let diff = fix.w(&["diff"]);
    assert!(diff.contains("+    let n = 30;") && !diff.contains("n = 20;"));
    omo()
        .arg("status")
        .arg(fix.root())
        .args(["--workspace", "w"])
        .assert()
        .success()
        .stdout(predicate::str::contains("base: change b"));
}

#[test]
fn a_push_says_what_it_loses_about_a_stack() {
    let fix = Fixture::stacked();
    let remote = tempdir().unwrap();
    omo().arg("init").arg(remote.path()).assert().success();
    let url = remote.path().to_str().unwrap();
    fix.ok(&["submit", "s", "--title", "s", "b", "c"]);
    fix.run(&["push", url, "s"])
        .success()
        .stderr(predicate::str::contains("the edits of ws/w"))
        .stderr(predicate::str::contains("one submission per change"));
}

#[test]
fn help_lists_the_stack_commands() {
    let out = text(&omo().arg("--help").assert().success().get_output().stdout);
    for verb in [
        "stack", "new", "absorb", "reorder", "split", "fold", "log", "show",
    ] {
        let line = out.lines().find(|l| l.trim_start().starts_with(verb));
        assert!(line.is_some(), "no {verb} in {out}");
    }
    assert!(!out.contains("ot implemented"));
}
