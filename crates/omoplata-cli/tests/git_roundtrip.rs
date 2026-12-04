//! The git round trip on a real repository, end to end through `omo`
//! (issues #30, #32, #34): import a shallow clone, start a workspace on the
//! imported trunk, land work natively, bridge it back into git, and import the
//! result again. Guarded on `git` being on PATH.

use std::path::Path;
use std::process::Command as StdCommand;

use assert_cmd::Command;
use predicates::prelude::*;

fn omo() -> Command {
    let mut cmd = Command::cargo_bin("omo").unwrap();
    // Reproducible bridged commits, and no dependence on the host identity.
    cmd.env("SOURCE_DATE_EPOCH", "1700000000")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL");
    cmd
}

fn git_available() -> bool {
    StdCommand::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .args([
            "-c",
            "user.email=test@omoplata.dev",
            "-c",
            "user.name=Omoplata Test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A three-commit source with an executable script, cloned at depth 1, plus an
/// initialized omo store. Returns `(tempdir, clone root, store root)`.
fn fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let work = tempfile::tempdir().unwrap();
    let src = work.path().join("src");
    std::fs::create_dir_all(src.join("lib")).unwrap();
    git(&src, &["init", "-q", "-b", "main"]);
    std::fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(src.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(src.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    git(&src, &["add", "-A"]);
    git(&src, &["update-index", "--chmod=+x", "run.sh"]);
    git(&src, &["commit", "-q", "-m", "one"]);
    std::fs::write(src.join("lib").join("a.rs"), "pub fn a() {}\n").unwrap();
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "two"]);
    std::fs::write(src.join("lib").join("b.rs"), "pub fn b() {}\n").unwrap();
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "three"]);
    let url = format!("file://{}", src.display());
    git(work.path(), &["clone", "-q", "--depth", "1", &url, "clone"]);
    let clone = work.path().join("clone");
    let store = work.path().join("store");
    omo().arg("init").arg(&store).assert().success();
    (work, clone, store)
}

fn land(store: &Path, id: &str, title: &str, change: &str) {
    omo()
        .args(["submit", id, "-t", title, change, "--repo"])
        .arg(store)
        .assert()
        .success();
    omo()
        .args(["land", id, "--repo"])
        .arg(store)
        .assert()
        .success();
}

#[test]
fn import_seeds_refs_oplog_id_map_and_trunk() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (_work, clone, store) = fixture();
    let head = git(&clone, &["rev-parse", "HEAD"]);
    let head_tree_lib = git(&clone, &["rev-parse", "HEAD:lib"]);

    // #30: the depth-1 clone imports, its boundary treated as a root.
    omo()
        .args(["git", "import"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("shallow boundary: 1 commit(s)"))
        .stdout(predicate::str::contains("trunk: seeded from HEAD"));

    // #32: the imported tip has refs, op-log entries and a name.
    let omo_id = {
        let out = omo()
            .args(["git", "id", &head, "--repo"])
            .arg(&store)
            .assert()
            .success();
        let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        let id = stdout.split_whitespace().next().unwrap().to_owned();
        assert!(stdout.contains(" commit "), "{stdout}");
        id
    };
    omo()
        .args(["ref", "list", "--repo"])
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("git/heads/main {omo_id}")))
        .stdout(predicate::str::contains(format!(
            "reconciled/trunk {omo_id}"
        )))
        .stdout(predicate::str::contains(format!(
            "public/git-import {omo_id}"
        )));
    omo()
        .args(["op", "log", "--repo"])
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("git import {head}")));
    omo()
        .args(["revset", "landed(trunk)", "--repo"])
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains(omo_id.as_str()));
    // `omo cat` accepts an imported git oid (prefix) directly.
    omo()
        .args(["cat", &head_tree_lib[..10], "--repo"])
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("b.rs"));
    let map = std::fs::read_to_string(store.join(".omoplata/git/map")).unwrap();
    assert!(map
        .lines()
        .any(|l| l.starts_with(&head) && l.contains(" commit ")));

    // Re-importing the same history is a no-op for trunk and the op log.
    omo()
        .args(["git", "import"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("op-log entries:   0"))
        .stdout(predicate::str::contains(
            "trunk: already at the imported tip",
        ));
}

#[test]
fn workspace_from_trunk_lands_and_bridges_back_to_git() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (work, clone, store) = fixture();
    omo()
        .args(["git", "import"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();

    // #32: a workspace starts on the imported tip.
    let ws = work.path().join("w1");
    omo()
        .args(["workspace", "add", "w1"])
        .arg(&ws)
        .args(["--from", "trunk", "--repo"])
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("started from trunk"));
    assert_eq!(
        std::fs::read_to_string(ws.join("lib").join("b.rs")).unwrap(),
        "pub fn b() {}\n"
    );
    std::fs::write(ws.join("pilot.rs"), "pub fn pilot() {}\n").unwrap();
    land(&store, "s1", "Add pilot", "ws/w1");

    // #34: the landing becomes a git commit on omo/trunk, parented on the
    // imported HEAD, with the executable bit carried over.
    let head = git(&clone, &["rev-parse", "HEAD"]);
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .args(["--repo"])
        .arg(&store)
        .args(["--author", "Ada <ada@example.com>"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Add pilot"))
        .stdout(predicate::str::contains(
            "bridged 1 commit(s) to refs/heads/omo/trunk",
        ));
    assert_eq!(git(&clone, &["rev-parse", "omo/trunk^"]), head);
    assert_eq!(
        git(
            &clone,
            &["log", "-1", "--format=%s|%an <%ae>|%at", "omo/trunk"]
        ),
        "Add pilot|Ada <ada@example.com>|1700000000"
    );
    assert_eq!(
        git(
            &clone,
            &["log", "--format=%h", "omo/trunk", "--", "pilot.rs"]
        )
        .lines()
        .count(),
        1,
        "pilot.rs is in git history"
    );
    let tree = git(&clone, &["ls-tree", "omo/trunk"]);
    assert!(
        tree.contains("100755 blob") && tree.contains("run.sh"),
        "{tree}"
    );
    // Unchanged subtrees are the original git trees.
    assert_eq!(
        git(&clone, &["rev-parse", "omo/trunk:lib"]),
        git(&clone, &["rev-parse", "HEAD:lib"])
    );
    git(&clone, &["fsck", "--no-dangling"]);

    // Incremental: a second run with nothing new writes nothing.
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("up to date"));

    // A second landing appends exactly one commit.
    std::fs::write(ws.join("lib").join("c.rs"), "pub fn c() {}\n").unwrap();
    land(&store, "s2", "Add c", "ws/w1");
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("bridged 1 commit(s)"));
    assert_eq!(
        git(&clone, &["log", "--format=%s", "-2", "omo/trunk"]),
        "Add c\nAdd pilot"
    );

    // Round trip: fast-forward git main, add a git-side commit, import again,
    // and trunk follows; the next bridge parents on the git-side commit.
    git(&clone, &["merge", "-q", "--ff-only", "omo/trunk"]);
    std::fs::write(clone.join("NOTES.md"), "from git\n").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "git side"]);
    let git_side = git(&clone, &["rev-parse", "HEAD"]);
    omo()
        .args(["git", "import"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("trunk: fast-forwarded to HEAD"));
    let ws2 = work.path().join("w2");
    omo()
        .args(["workspace", "add", "w2"])
        .arg(&ws2)
        .args(["--from", "trunk", "--repo"])
        .arg(&store)
        .assert()
        .success();
    assert!(ws2.join("NOTES.md").is_file());
    std::fs::write(ws2.join("more.rs"), "pub fn more() {}\n").unwrap();
    land(&store, "s3", "Add more", "ws/w2");
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();
    assert_eq!(git(&clone, &["rev-parse", "omo/trunk^"]), git_side);
}

#[test]
fn bridge_refuses_to_clobber_git_state() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (work, clone, store) = fixture();
    omo()
        .args(["git", "import"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();
    let ws = work.path().join("w1");
    omo()
        .args(["workspace", "add", "w1"])
        .arg(&ws)
        .args(["--from", "trunk", "--repo"])
        .arg(&store)
        .assert()
        .success();
    std::fs::write(ws.join("x.rs"), "pub fn x() {}\n").unwrap();
    land(&store, "s1", "Add x", "ws/w1");

    // The checked-out branch is refused, and nothing is recorded.
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .args(["--branch", "main", "--repo"])
        .arg(&store)
        .assert()
        .failure()
        .stderr(predicate::str::contains("checked out"));
    assert!(
        !store.join(".omoplata/git/bridge/trunk.json").exists() || {
            let state =
                std::fs::read_to_string(store.join(".omoplata/git/bridge/trunk.json")).unwrap();
            !state.contains("Add x")
        }
    );

    // A branch someone moved in git is never overwritten.
    git(&clone, &["branch", "omo/trunk", "HEAD"]);
    std::fs::write(clone.join("y"), "y\n").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "unrelated"]);
    git(&clone, &["branch", "-f", "omo/trunk", "HEAD"]);
    let moved = git(&clone, &["rev-parse", "omo/trunk"]);
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "refusing to move refs/heads/omo/trunk",
        ));
    assert_eq!(git(&clone, &["rev-parse", "omo/trunk"]), moved);
}

#[test]
fn workspace_from_refuses_a_non_empty_directory() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (work, clone, store) = fixture();
    omo()
        .args(["git", "import"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();
    let ws = work.path().join("busy");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("keep.txt"), "mine\n").unwrap();
    omo()
        .args(["workspace", "add", "busy"])
        .arg(&ws)
        .args(["--from", "trunk", "--repo"])
        .arg(&store)
        .assert()
        .failure()
        .stderr(predicate::str::contains("is not empty"));
    assert_eq!(
        std::fs::read_to_string(ws.join("keep.txt")).unwrap(),
        "mine\n"
    );
    omo()
        .args(["workspace", "add", "nope"])
        .arg(work.path().join("nope"))
        .args(["--from", "no-such-thing", "--repo"])
        .arg(&store)
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot start from"));
}
