//! Changes on pull request branches (ADR-0037): `omo git publish`, `omo git
//! pull` and `omo update`, with a git repository that merges the way GitHub
//! does.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};
use tempfile::{tempdir, TempDir};

/// Far enough apart that edits to different functions never touch.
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

/// `hub` is the shared git repository, `git` a clone of it with no branch
/// checked out, `omo` the omo repository beside it, and `w` a workspace on main.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fix = Self {
            dir: tempdir().unwrap(),
        };
        let hub = fix.path("hub");
        std::fs::create_dir(&hub).unwrap();
        fix.git("hub", &["init", "-q", "-b", "main"]);
        std::fs::write(hub.join("lib.rs"), LIB).unwrap();
        std::fs::write(hub.join("notes.txt"), "a\nb\nc\nd\ne\n").unwrap();
        std::fs::write(hub.join("old.txt"), "old\n").unwrap();
        fix.commit("hub", "Start");
        fix.git("hub", &["switch", "-q", "--detach"]);
        fix.git("", &["clone", "-q", "hub", "git"]);
        fix.git("git", &["switch", "-q", "--detach", "origin/main"]);
        fix.git("git", &["branch", "-q", "-D", "main"]);
        fix.new_omo("omo");
        fix.workspace("w");
        fix
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn git(&self, dir: &str, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.email=t@example.com", "-c", "user.name=T"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(self.path(dir))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {err}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(&self, dir: &str, message: &str) {
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-q", "-m", message]);
    }

    fn new_omo(&self, name: &str) {
        omo().arg("init").arg(self.path(name)).assert().success();
        self.sync_in(name);
    }

    fn run_in(&self, repo: &str, args: &[&str]) -> assert_cmd::assert::Assert {
        omo()
            .args(args)
            .arg("--repo")
            .arg(self.path(repo))
            .current_dir(self.dir.path())
            .assert()
    }

    fn run(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        self.run_in("omo", args)
    }

    fn ok(&self, args: &[&str]) -> String {
        text(&self.run(args).success().get_output().stdout)
    }

    fn workspace(&self, name: &str) {
        self.ok(&["workspace", "add", name, name, "--from", "trunk"]);
    }

    /// `git fetch`, then bring omo's trunk to main.
    fn sync_in(&self, repo: &str) {
        self.git("git", &["fetch", "-q", "--prune"]);
        self.run_in(repo, &["git", "import", "git", "--trunk", "origin/main"])
            .success()
            .stdout(predicate::str::contains("not moved").not());
    }

    fn sync(&self) {
        self.sync_in("omo");
    }

    fn publish(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        self.run(&[&["git", "publish", "git"], args].concat())
    }

    /// Publish workspace `ws` to branch `pr` and push it.
    fn publish_ok(&self, ws: &str) {
        self.publish(&["-b", "pr", "--workspace", ws, "-m", "Change"])
            .success();
        self.git("git", &["push", "-q", "origin", "pr"]);
    }

    fn pull(&self, ws: &str) -> assert_cmd::assert::Assert {
        self.git("git", &["fetch", "-q", "--prune"]);
        self.run(&["git", "pull", "git", "-b", "pr", "--workspace", ws])
    }

    /// Someone else commits to `branch` of the shared repository.
    fn push_to(&self, branch: &str, file: &str, from: &str, to: &str) {
        self.git("hub", &["switch", "-q", branch]);
        edit(&self.path("hub").join(file), from, to);
        self.commit("hub", "From someone else");
        self.git("hub", &["switch", "-q", "--detach"]);
    }

    /// Merge `pr` as GitHub's "Squash and merge" does, and delete the branch.
    fn squash_merge(&self) {
        self.git("hub", &["switch", "-q", "main"]);
        self.git("hub", &["merge", "-q", "--squash", "pr"]);
        self.commit("hub", "Change (#1)");
        self.git("hub", &["branch", "-q", "-D", "pr"]);
        self.git("hub", &["switch", "-q", "--detach"]);
        self.git("git", &["branch", "-q", "-D", "pr"]);
    }

    fn edit(&self, file: &str, from: &str, to: &str) {
        edit(&self.dir.path().join(file), from, to);
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.path(file)).unwrap()
    }

    fn show(&self, rev: &str) -> String {
        self.git("git", &["show", rev])
    }

    /// The files that `pr` changes compared with main, as a pull request shows
    /// them.
    fn changed(&self) -> String {
        let args = ["diff", "--name-status", "--no-renames", "origin/main...pr"];
        self.git("git", &args).replace('\t', " ")
    }

    /// The subjects of the commits a pull request of `pr` has, newest first.
    fn log(&self) -> Vec<String> {
        let log = self.git("git", &["log", "--format=%s", "origin/main..pr"]);
        log.lines().map(str::to_owned).collect()
    }
}

fn edit(path: &Path, from: &str, to: &str) {
    let old = std::fs::read_to_string(path).unwrap();
    assert!(old.contains(from), "no {from:?} in:\n{old}");
    std::fs::write(path, old.replacen(from, to, 1)).unwrap();
}

fn omo() -> Command {
    let mut cmd = Command::cargo_bin("omo").unwrap();
    cmd.env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com");
    cmd
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[test]
fn a_branch_holds_one_change_and_nothing_else() {
    let fix = Fixture::new();
    fix.workspace("other");
    fix.edit("other/notes.txt", "a\n", "A\n");
    fix.ok(&["submit", "s", "-t", "Other", "ws/other"]);
    fix.ok(&["land", "s"]);

    fix.edit("w/lib.rs", "n = 1", "n = 10");
    std::fs::remove_file(fix.path("w/old.txt")).unwrap();
    std::fs::create_dir(fix.path("w/bin")).unwrap();
    std::fs::write(fix.path("w/bin/new"), "new\n").unwrap();
    fix.ok(&["submit", "p", "-t", "Ten", "ws/w"]);
    fix.publish(&["ws/w", "-b", "pr"])
        .success()
        .stdout(predicate::str::contains("published [ws/w] to pr"));
    assert_eq!(fix.changed(), "A bin/new\nM lib.rs\nD old.txt");
    assert_eq!(fix.log(), ["Ten"], "the submission's title");
    let who = fix.git("git", &["log", "-1", "--format=%an <%ae>", "pr"]);
    assert_eq!(who, "Ada <ada@example.com>");
    fix.git("git", &["fsck", "--strict", "--no-dangling"]);

    fix.publish(&["ws/w", "-b", "pr"])
        .success()
        .stdout(predicate::str::contains("up to date"));
    // Landing it in omo as well makes no difference to the branch.
    fix.ok(&["land", "p"]);
    fix.publish(&["ws/w", "-b", "pr"])
        .success()
        .stdout(predicate::str::contains("up to date"));
    assert_eq!(fix.log().len(), 1);
}

#[test]
fn an_unedited_change_makes_no_branch() {
    let fix = Fixture::new();
    fix.publish(&["-b", "pr"])
        .success()
        .stdout(predicate::str::contains("nothing to publish"));
    assert_eq!(fix.git("git", &["branch", "--list", "pr"]), "");
}

#[test]
fn review_fixes_are_new_commits_and_main_is_merged_in() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.publish_ok("w");
    fix.edit("w/lib.rs", "n = 10", "n = 11");
    fix.publish_ok("w");
    assert_eq!(fix.log().len(), 2);

    fix.push_to("main", "lib.rs", "n = 3", "n = 30");
    fix.sync();
    fix.publish(&["-b", "pr", "-m", "Merge"])
        .success()
        .stdout(predicate::str::contains("with main merged"));
    let lib = fix.show("pr:lib.rs");
    assert!(lib.contains("n = 11") && lib.contains("n = 30"), "{lib}");
    assert_eq!(fix.changed(), "M lib.rs");
    fix.git("git", &["push", "-q", "origin", "pr"]);
}

#[test]
fn after_a_squash_merge_the_next_branch_starts_clean() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.publish_ok("w");
    fix.push_to("main", "notes.txt", "a\n", "A\n");
    fix.squash_merge();
    fix.sync();

    // The same branch name again, from a new workspace.
    fix.workspace("next");
    fix.edit("next/lib.rs", "n = 2", "n = 20");
    fix.publish(&["-b", "pr", "--workspace", "next", "-m", "Next"])
        .success()
        .stdout(predicate::str::contains("published [ws/next]"));
    assert_eq!(fix.log(), ["Next"]);
    assert_eq!(fix.changed(), "M lib.rs");
    assert!(fix.show("pr:lib.rs").contains("n = 10"));
}

#[test]
fn a_conflict_writes_nothing_and_update_resolves_it() {
    let fix = Fixture::new();
    fix.edit("w/notes.txt", "c\n", "mine\n");
    fix.push_to("main", "notes.txt", "c\n", "theirs\n");
    fix.sync();
    fix.publish(&["-b", "pr"])
        .code(1)
        .stderr(predicate::str::contains("notes.txt").and(predicate::str::contains("omo update")));
    assert_eq!(fix.git("git", &["branch", "--list", "pr"]), "");

    fix.run(&["update"]).code(3);
    let notes = fix.read("w/notes.txt");
    assert!(notes.contains("<<<<<<<") && notes.contains("theirs"));
    // Unresolved, it still does not leave omo.
    fix.publish(&["-b", "pr"]).code(1);
    std::fs::write(fix.path("w/notes.txt"), "a\nb\nboth\nd\ne\n").unwrap();
    fix.publish_ok("w");
    assert_eq!(fix.show("pr:notes.txt"), "a\nb\nboth\nd\ne");
    assert_eq!(fix.changed(), "M notes.txt");
}

#[test]
fn update_brings_main_in_and_undo_takes_it_back() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.ok(&["new", "upper"]);
    fix.edit("w/lib.rs", "n = 2", "n = 20");
    fix.push_to("main", "lib.rs", "n = 3", "n = 30");
    fix.sync();
    let before = fix.read("w/lib.rs");
    fix.ok(&["update"]);
    let after = fix.read("w/lib.rs");
    for n in ["n = 10", "n = 20", "n = 30"] {
        assert!(after.contains(n), "{after}");
    }
    let status = fix.ok(&["diff"]);
    assert!(status.contains("n = 20") && !status.contains("n = 30"));
    assert!(fix.ok(&["update"]).contains("already on the latest trunk"));

    fix.ok(&["op", "undo"]);
    assert_eq!(fix.read("w/lib.rs"), before);

    // The updated stack still lands as its own edits.
    fix.ok(&["update"]);
    fix.ok(&["submit", "s", "-t", "Both", "ws/w", "upper"]);
    fix.ok(&["land", "s"]);
    fix.workspace("fresh");
    assert_eq!(fix.read("fresh/lib.rs"), after);
    let err = fix.run(&["update", "--workspace", "w"]).code(2);
    err.stderr(predicate::str::contains("has landed"));
}

#[test]
fn changes_of_a_stack_can_be_published_apart_or_together() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.ok(&["new", "upper"]);
    fix.edit("w/lib.rs", "n = 2", "n = 20");
    fix.publish(&["upper", "-b", "pr"]).success();
    let lib = fix.show("pr:lib.rs");
    assert!(lib.contains("n = 1;") && lib.contains("n = 20"), "{lib}");
    // A branch keeps what is on it when another change joins.
    fix.publish(&["ws/w", "-b", "pr"])
        .success()
        .stdout(predicate::str::contains("published [ws/w, upper]"));
    let lib = fix.show("pr:lib.rs");
    assert!(lib.contains("n = 10") && lib.contains("n = 20"), "{lib}");
}

#[test]
fn a_change_that_adds_nothing_yet_still_joins_the_branch() {
    let fix = Fixture::new();
    fix.ok(&["new", "upper"]);
    fix.edit("w/lib.rs", "n = 2", "n = 20");
    fix.publish(&["upper", "-b", "pr"]).success();
    // One change below, and one in a workspace newer than the branch.
    fix.workspace("late");
    for change in ["ws/w", "ws/late"] {
        fix.publish(&[change, "-b", "pr"])
            .success()
            .stdout(predicate::str::contains("up to date"));
    }
    fix.edit("late/lib.rs", "n = 3", "n = 30");
    fix.ok(&["switch", "ws/w", "--workspace", "w"]);
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.publish(&["upper", "-b", "pr"]).success();
    let lib = fix.show("pr:lib.rs");
    for edit in ["n = 10", "n = 20", "n = 30"] {
        assert!(lib.contains(edit), "{edit} is missing: {lib}");
    }
}

#[test]
fn someone_elses_commit_is_never_taken_off_the_branch() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.publish_ok("w");
    fix.push_to("pr", "lib.rs", "n = 3", "n = 30");
    fix.git("git", &["fetch", "-q"]);
    fix.edit("w/lib.rs", "n = 2", "n = 20");
    let before = fix.git("git", &["rev-parse", "pr"]);
    fix.publish(&["-b", "pr"])
        .code(2)
        .stderr(predicate::str::contains("omo git pull"));
    assert_eq!(fix.git("git", &["rev-parse", "pr"]), before);

    fix.pull("w").success();
    assert!(fix.read("w/lib.rs").contains("n = 30"));
    // Undoing the pull takes back the claim too.
    fix.ok(&["op", "undo"]);
    assert!(!fix.read("w/lib.rs").contains("n = 30"));
    fix.publish(&["-b", "pr"]).code(2);

    fix.pull("w").success();
    fix.publish_ok("w");
    let lib = fix.show("pr:lib.rs");
    for n in ["n = 10", "n = 20", "n = 30"] {
        assert!(lib.contains(n), "{lib}");
    }
    fix.pull("w")
        .success()
        .stdout(predicate::str::contains("nothing to pull"));
}

#[test]
fn a_new_container_continues_a_branch() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    std::fs::remove_file(fix.path("w/old.txt")).unwrap();
    fix.publish_ok("w");
    fix.push_to("main", "lib.rs", "n = 3", "n = 30");

    fix.new_omo("omo2");
    let run = |args: &[&str]| fix.run_in("omo2", args);
    run(&["workspace", "add", "w2", "w2", "--from", "trunk"]).success();
    fix.edit("w2/lib.rs", "n = 2", "n = 20");
    run(&["git", "publish", "git", "-b", "pr"]).code(2);
    run(&["git", "pull", "git", "-b", "pr"]).success();
    assert!(!fix.path("w2/old.txt").exists());
    run(&["git", "publish", "git", "-b", "pr"]).success();
    let lib = fix.show("pr:lib.rs");
    for n in ["n = 10", "n = 20", "n = 30"] {
        assert!(lib.contains(n), "{lib}");
    }
    assert_eq!(fix.changed(), "M lib.rs\nD old.txt");
}

#[test]
fn a_workspace_made_anew_does_not_empty_the_branch() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.publish_ok("w");
    fix.ok(&["workspace", "remove", "w"]);
    std::fs::remove_dir_all(fix.path("w")).unwrap();
    fix.workspace("w");
    fix.edit("w/lib.rs", "n = 2", "n = 20");
    fix.publish(&["-b", "pr"]).code(2);
    fix.pull("w").success();
    fix.publish_ok("w");
    let lib = fix.show("pr:lib.rs");
    assert!(lib.contains("n = 10") && lib.contains("n = 20"), "{lib}");
}

#[test]
fn pulling_a_conflict_carries_it() {
    let fix = Fixture::new();
    fix.edit("w/notes.txt", "c\n", "mine\n");
    fix.publish_ok("w");
    fix.push_to("pr", "notes.txt", "mine\n", "theirs\n");
    fix.edit("w/notes.txt", "mine\n", "mine again\n");
    fix.pull("w")
        .code(3)
        .stderr(predicate::str::contains("1 conflict value(s)"));
    fix.publish(&["-b", "pr"]).code(1);
    std::fs::write(fix.path("w/notes.txt"), "a\nb\nboth\nd\ne\n").unwrap();
    fix.publish_ok("w");
    assert_eq!(fix.show("pr:notes.txt"), "a\nb\nboth\nd\ne");
}

#[test]
fn a_checked_out_or_diverged_branch_is_refused() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.git("git", &["switch", "-q", "-c", "pr"]);
    fix.publish(&["-b", "pr"]).code(2);
    fix.git("git", &["switch", "-q", "--detach"]);
    fix.publish_ok("w");
    fix.push_to("pr", "lib.rs", "n = 3", "n = 30");
    fix.git("git", &["fetch", "-q"]);
    let tree = fix.git("git", &["rev-parse", "pr^{tree}"]);
    let other = fix.git("git", &["commit-tree", &tree, "-p", "pr", "-m", "x"]);
    fix.git("git", &["branch", "-q", "-f", "pr", &other]);
    fix.publish(&["-b", "pr"])
        .code(2)
        .stderr(predicate::str::contains("diverged"));
}

#[test]
fn a_pull_that_conflicts_only_in_a_change_above_says_so() {
    let fix = Fixture::new();
    fix.edit("w/notes.txt", "a\n", "A\n");
    fix.publish_ok("w");
    fix.ok(&["new", "upper"]);
    fix.edit("w/notes.txt", "c\n", "mine\n");
    fix.ok(&["stack"]);
    fix.ok(&["switch", "ws/w"]);
    fix.push_to("pr", "notes.txt", "c\n", "theirs\n");
    fix.pull("w").code(3).stderr(predicate::str::contains(
        "upper, now carrying 1 conflict value(s)",
    ));
    // The lower change itself is clean, so its branch can go on.
    assert_eq!(fix.read("w/notes.txt"), "A\nb\ntheirs\nd\ne\n");
    fix.publish(&["ws/w", "-b", "pr"]).success();
}

#[test]
fn expired_history_does_not_forget_what_omo_holds() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.publish_ok("w");
    // A newer main lets the publish be folded into the checkpoint.
    fix.push_to("main", "notes.txt", "a\n", "A\n");
    fix.sync();
    fix.ok(&["op", "expire", "--keep", "0"]);
    fix.edit("w/lib.rs", "n = 10", "n = 11");
    fix.publish_ok("w");
    assert!(fix.show("pr:lib.rs").contains("n = 11"));

    // It does remember that a workspace was made anew.
    fix.push_to("main", "notes.txt", "e\n", "E\n");
    fix.sync();
    fix.ok(&["workspace", "remove", "w"]);
    std::fs::remove_dir_all(fix.path("w")).unwrap();
    fix.workspace("w");
    fix.ok(&["op", "expire", "--keep", "0"]);
    fix.publish(&["-b", "pr"]).code(2);
}

#[test]
fn what_is_read_and_written_is_checked_against_git() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.publish_ok("w");
    fix.push_to("pr", "notes.txt", "a\n", "theirs\n");
    fix.pull("w").success();
    let journal = fix.read("omo/.omoplata/stats.jsonl");
    let passed = |what: &str| journal.lines().filter(|l| l.contains(what)).count();
    assert_eq!(passed("\"git publish\""), 1, "{journal}");
    // The import, and what the publish and the pull read.
    assert_eq!(passed("\"git import\""), 3, "{journal}");
}

/// Whatever a reviewer does and wherever it is pulled to, the next publish has
/// it, or the pull is refused and says where to go.
#[test]
fn a_pull_into_any_change_of_a_stack_loses_nothing() {
    let edits = [
        ("lib.rs", "n = 10", "n = 1"), // takes back the lower change's edit
        ("lib.rs", "n = 20", "n = 2"), // takes back the upper one's
        ("lib.rs", "n = 20", "n = 21"),
        ("lib.rs", "n = 3", "n = 30"),
        ("notes.txt", "a\n", "A\n"),
    ];
    let mut refused = Vec::new();
    for (file, from, to) in edits {
        for target in ["ws/w", "upper"] {
            let fix = Fixture::new();
            fix.edit("w/lib.rs", "n = 1", "n = 10");
            fix.ok(&["new", "upper"]);
            fix.edit("w/lib.rs", "n = 2", "n = 20");
            let both = ["ws/w", "upper", "-b", "pr"];
            fix.publish(&both).success();
            fix.git("git", &["push", "-q", "origin", "pr"]);
            fix.push_to("pr", file, from, to);
            let theirs = fix.git("hub", &["show", &format!("pr:{file}")]);
            // Main moves too, elsewhere.
            fix.push_to("main", "old.txt", "old", "new");
            fix.sync();
            fix.ok(&["switch", target]);
            let pull = fix.pull("w");
            if !pull.get_output().status.success() {
                pull.code(2)
                    .stderr(predicate::str::contains("pull there (nothing was changed)"));
                refused.push((from, to, target));
                fix.publish(&both).code(2);
                fix.ok(&["switch", "upper"]);
                fix.pull("w").success();
            }
            fix.publish(&both).success();
            let ours = fix.show(&format!("pr:{file}"));
            assert_eq!(ours, theirs, "{from} to {to}, pulled into {target}");
        }
    }
    let upper_only = ["n = 2", "n = 21"].map(|to| ("n = 20", to, "ws/w"));
    assert_eq!(refused, upper_only);
}

#[test]
fn an_edit_that_repeats_an_unpublished_change_is_not_lost() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.ok(&["new", "upper"]);
    fix.edit("w/lib.rs", "n = 2", "n = 20");
    fix.publish(&["upper", "-b", "pr"]).success();
    fix.git("git", &["push", "-q", "origin", "pr"]);
    // The lower change makes this edit too, and is not on the branch.
    fix.push_to("pr", "lib.rs", "n = 1;", "n = 10;");
    fix.pull("w").code(2);
    fix.ok(&["switch", "ws/w"]);
    fix.pull("w").success();
    fix.publish(&["upper", "-b", "pr"]).success();
    let lib = fix.show("pr:lib.rs");
    assert!(lib.contains("n = 10") && lib.contains("n = 20"), "{lib}");
}

#[test]
fn an_up_to_date_publish_moves_the_local_branch() {
    let fix = Fixture::new();
    fix.edit("w/lib.rs", "n = 1", "n = 10");
    fix.publish_ok("w");
    let push = || fix.git("git", &["push", "-q", "origin", "pr"]);
    let publish = || {
        let up_to_date = predicate::str::contains("up to date");
        fix.publish(&["-b", "pr"]).success().stdout(up_to_date);
        let tip = fix.git("git", &["rev-parse", "pr"]);
        assert_eq!(tip, fix.git("git", &["rev-parse", "origin/pr"]));
    };
    // Behind the remote, after a pull.
    fix.push_to("pr", "notes.txt", "a\n", "theirs\n");
    fix.pull("w").success();
    publish();
    push();
    // Not there at all, as in a new container.
    fix.git("git", &["branch", "-q", "-D", "pr"]);
    publish();
    push();
}
