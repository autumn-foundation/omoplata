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
            "public/trunk/git-import {omo_id}"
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

/// A deletion and a rename in a workspace reach git as such (ADR-0034).
#[test]
fn a_landed_deletion_reaches_git() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (work, clone, store) = fixture();
    let ws = work.path().join("ws");
    omo()
        .args(["git", "import"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();
    omo()
        .args(["workspace", "add", "w1"])
        .arg(&ws)
        .args(["--from", "trunk", "--repo"])
        .arg(&store)
        .assert()
        .success();
    std::fs::remove_file(ws.join("run.sh")).unwrap();
    std::fs::rename(ws.join("lib/b.rs"), ws.join("lib/c.rs")).unwrap();
    land(&store, "s1", "Drop files", "ws/w1");
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();
    assert_eq!(
        git(
            &clone,
            &["diff", "--name-status", "-M", "HEAD", "omo/trunk"]
        ),
        "R100\tlib/b.rs\tlib/c.rs\nD\trun.sh"
    );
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

/// Import, start a workspace on trunk, and land `files` as submission `s1`.
fn land_on_imported_trunk(
    work: &Path,
    clone: &Path,
    store: &Path,
    files: &[(&str, &str)],
) -> std::path::PathBuf {
    omo()
        .args(["git", "import"])
        .arg(clone)
        .arg("--repo")
        .arg(store)
        .assert()
        .success();
    let ws = work.join("w1");
    omo()
        .args(["workspace", "add", "w1"])
        .arg(&ws)
        .args(["--from", "trunk", "--repo"])
        .arg(store)
        .assert()
        .success();
    for (path, text) in files {
        std::fs::write(ws.join(path), text).unwrap();
    }
    land(store, "s1", "Omo side", "ws/w1");
    ws
}

/// Commit `files` on the clone's checked-out `main`, returning the commit.
fn git_commit(clone: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (path, text) in files {
        std::fs::write(clone.join(path), text).unwrap();
    }
    git(clone, &["add", "-A"]);
    git(clone, &["commit", "-q", "-m", message]);
    git(clone, &["rev-parse", "HEAD"])
}

fn import(clone: &Path, store: &Path, merge: bool) -> assert_cmd::assert::Assert {
    let mut cmd = omo();
    cmd.args(["git", "import"])
        .arg(clone)
        .arg("--repo")
        .arg(store);
    if merge {
        cmd.arg("--merge");
    }
    cmd.assert()
}

#[test]
fn diverged_trunk_merges_and_bridges_a_two_parent_commit() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (work, clone, store) = fixture();
    let fork = git(&clone, &["rev-parse", "HEAD"]);
    // omo adds a file and a definition at the end of lib/a.rs ...
    land_on_imported_trunk(
        work.path(),
        &clone,
        &store,
        &[
            ("pilot.rs", "pub fn pilot() {}\n"),
            ("lib/a.rs", "pub fn a() {}\n\npub fn a2() {}\n"),
        ],
    );
    // ... while git adds an executable script and a definition at the start.
    std::fs::write(clone.join("tool.sh"), "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            clone.join("tool.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    // ... and makes main.rs executable without touching its content.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            clone.join("main.rs"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    git(&clone, &["add", "tool.sh", "main.rs"]);
    git(
        &clone,
        &["update-index", "--chmod=+x", "tool.sh", "main.rs"],
    );
    let git_side = git_commit(
        &clone,
        &[("lib/a.rs", "pub fn a0() {}\n\npub fn a() {}\n")],
        "git side",
    );

    // Without --merge, trunk is left alone and the way forward is named.
    import(&clone, &store, false)
        .success()
        .stdout(predicate::str::contains("rerun with `--merge`"));

    import(&clone, &store, true)
        .success()
        .stdout(predicate::str::contains(format!(
            "trunk: merged HEAD (git {}) over base {}",
            &git_side[..7],
            &fork[..7]
        )))
        .stdout(predicate::str::contains("1 merged through the kernel gate"));
    // A second import finds nothing new to merge.
    import(&clone, &store, true)
        .success()
        .stdout(predicate::str::contains("already merged into trunk"));

    // Trunk holds both sides.
    let ws2 = work.path().join("w2");
    omo()
        .args(["workspace", "add", "w2"])
        .arg(&ws2)
        .args(["--from", "trunk", "--repo"])
        .arg(&store)
        .assert()
        .success();
    assert!(ws2.join("pilot.rs").is_file());
    assert!(ws2.join("tool.sh").is_file());
    assert_eq!(
        std::fs::read_to_string(ws2.join("lib").join("a.rs")).unwrap(),
        "pub fn a0() {}\n\npub fn a() {}\n\npub fn a2() {}\n"
    );

    // The bridge writes the omo landing, then a merge commit whose second
    // parent is the git-side commit.
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("bridged 2 commit(s)"))
        .stdout(predicate::str::contains("Merge git main"));
    assert_eq!(git(&clone, &["rev-parse", "omo/trunk^2"]), git_side);
    assert_eq!(
        git(&clone, &["log", "-1", "--format=%s", "omo/trunk^1"]),
        "Omo side"
    );
    assert_eq!(git(&clone, &["rev-parse", "omo/trunk^1^"]), fork);
    // The script git added keeps its executable bit through the merge.
    assert!(git(&clone, &["ls-tree", "omo/trunk", "tool.sh"]).starts_with("100755"));
    // A mode-only change on the git side survives too.
    assert!(git(&clone, &["ls-tree", "omo/trunk", "main.rs"]).starts_with("100755"));
    assert!(git(&clone, &["ls-tree", "omo/trunk^1", "main.rs"]).starts_with("100644"));
    git(&clone, &["fsck", "--no-dangling"]);

    // Publishing is a fast-forward of git main, and the next import agrees.
    git(&clone, &["merge", "-q", "--ff-only", "omo/trunk"]);
    import(&clone, &store, true)
        .success()
        .stdout(predicate::str::contains(
            "trunk: already at the imported tip",
        ));
    let later = git_commit(&clone, &[("NOTES.md", "later\n")], "later");
    import(&clone, &store, false)
        .success()
        .stdout(predicate::str::contains(format!(
            "trunk: fast-forwarded to HEAD (git {})",
            &later[..7]
        )));
}

#[test]
fn a_pending_merge_moves_the_next_merge_base_forward() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (work, clone, store) = fixture();
    land_on_imported_trunk(work.path(), &clone, &store, &[("pilot.rs", "x\n")]);
    let g1 = git_commit(&clone, &[("NOTES.md", "one\n")], "g1");
    import(&clone, &store, true)
        .success()
        .stdout(predicate::str::contains("trunk: merged"));
    // Git edits the file it added again, before the merge was bridged. The
    // base must be g1 (already in trunk), not the fork, or this would conflict.
    let g2 = git_commit(&clone, &[("NOTES.md", "two\n")], "g2");
    import(&clone, &store, true)
        .success()
        .stdout(predicate::str::contains(format!(
            "trunk: merged HEAD (git {}) over base {}",
            &g2[..7],
            &g1[..7]
        )));
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("bridged 3 commit(s)"));
    assert_eq!(git(&clone, &["rev-parse", "omo/trunk^2"]), g2);
    assert_eq!(git(&clone, &["rev-parse", "omo/trunk^1^2"]), g1);
    assert_eq!(git(&clone, &["show", "omo/trunk:NOTES.md"]), "two");
    git(&clone, &["merge", "-q", "--ff-only", "omo/trunk"]);
}

#[test]
fn conflicting_merge_exits_1_and_leaves_trunk_alone() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (work, clone, store) = fixture();
    let fork = git(&clone, &["rev-parse", "HEAD"]);
    land_on_imported_trunk(
        work.path(),
        &clone,
        &store,
        &[("main.rs", "fn main() { omo(); }\n")],
    );
    git_commit(&clone, &[("main.rs", "fn main() { git(); }\n")], "git side");
    import(&clone, &store, true)
        .code(1)
        .stdout(predicate::str::contains("conflict (content): main.rs"));
    // Nothing was recorded: the bridge writes only the omo landing, on the fork.
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success()
        .stdout(predicate::str::contains("bridged 1 commit(s)"));
    assert_eq!(git(&clone, &["rev-parse", "omo/trunk^"]), fork);
    assert_eq!(
        git(&clone, &["log", "-1", "--format=%P", "omo/trunk"]),
        fork
    );
}

#[test]
fn bridged_landing_pushes_to_a_bare_remote_over_the_wire() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping git round-trip test");
        return;
    }
    let (work, clone, store) = fixture();
    // The origin the shallow clone came from, as a bare repository.
    let remote = work.path().join("remote.git");
    git(
        work.path(),
        &["clone", "-q", "--bare", "src", remote.to_str().unwrap()],
    );
    let head = git(&clone, &["rev-parse", "HEAD"]);
    land_on_imported_trunk(
        work.path(),
        &clone,
        &store,
        &[("pilot.rs", "pub fn pilot() {}\n")],
    );
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();
    let bridged = git(&clone, &["rev-parse", "omo/trunk"]);

    // Publish the landing without `git push`.
    omo()
        .args(["git", "push"])
        .arg(&remote)
        .arg("omo/trunk:main")
        .arg("--from")
        .arg(&clone)
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "{}..{} refs/heads/main",
            &head[..7],
            &bridged[..7]
        )))
        .stdout(predicate::str::contains("packfile: 3 object(s)"));
    git(&remote, &["fsck", "--full", "--strict", "--no-dangling"]);
    assert_eq!(git(&remote, &["rev-parse", "main"]), bridged);
    assert_eq!(
        git(&remote, &["log", "--format=%s", "-2", "main"]),
        "Omo side\nthree"
    );

    // Pushing it again is a no-op.
    omo()
        .args(["git", "push"])
        .arg(&remote)
        .arg("omo/trunk:main")
        .arg("--from")
        .arg(&clone)
        .assert()
        .success()
        .stdout(predicate::str::contains("= refs/heads/main (up to date)"))
        .stdout(predicate::str::contains("packfile: 0 object(s)"));

    // Moving main back is not a fast-forward: refused with exit 1, remote kept.
    omo()
        .args(["git", "push"])
        .arg(&remote)
        .arg(format!("{head}:main"))
        .arg("--from")
        .arg(&clone)
        .assert()
        .code(1)
        .stdout(predicate::str::contains(
            "! refs/heads/main (non-fast-forward",
        ));
    assert_eq!(git(&remote, &["rev-parse", "main"]), bridged);

    // `+` forces it; a new branch is created alongside.
    omo()
        .args(["git", "push"])
        .arg(&remote)
        .arg(format!("+{head}:main"))
        .arg("omo/trunk:refs/heads/omo")
        .arg("--from")
        .arg(&clone)
        .assert()
        .success()
        .stdout(predicate::str::contains("[new] refs/heads/omo"));
    assert_eq!(git(&remote, &["rev-parse", "main"]), head);
    assert_eq!(git(&remote, &["rev-parse", "omo"]), bridged);
    git(&remote, &["fsck", "--full", "--strict", "--no-dangling"]);

    // A source that is neither a ref nor an oid is a usage error (exit 2).
    omo()
        .args(["git", "push"])
        .arg(&remote)
        .arg("no-such-branch")
        .arg("--from")
        .arg(&clone)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("is not a ref or a 40-hex oid"));
}

/// ADR-0029: `omo op expire` never folds an operation the git bridge has yet
/// to export, `omo gc` keeps what the git map and bridge name, and a bridge
/// that first runs after an expiry starts from the checkpoint's trunk.
#[test]
fn expiry_and_gc_leave_the_git_bridge_working() {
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
    std::fs::write(ws.join("pilot.rs"), "pub fn pilot() {}\n").unwrap();
    land(&store, "s1", "Add pilot", "ws/w1");
    omo()
        .args(["git", "bridge"])
        .arg(&clone)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();

    // Landed after the bridge ran: the bridge still needs these operations.
    std::fs::write(ws.join("lib").join("c.rs"), "pub fn c() {}\n").unwrap();
    land(&store, "s2", "Add c", "ws/w1");
    omo()
        .args(["op", "expire", "--keep", "0", "--repo"])
        .arg(&store)
        .assert()
        .success()
        .stderr(predicate::str::contains("a git bridge holds the horizon"));
    omo()
        .args(["gc", "--grace", "0", "--repo"])
        .arg(&store)
        .assert()
        .success();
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
    git(&clone, &["fsck", "--no-dangling"]);

    // A bridge into a fresh clone, first run after everything is expired,
    // exports the checkpoint's trunk.
    omo()
        .args(["op", "expire", "--keep", "0", "--repo"])
        .arg(&store)
        .assert()
        .success();
    let fresh = work.path().join("fresh");
    git(work.path(), &["init", "-q", "fresh"]);
    std::fs::remove_dir_all(store.join(".omoplata").join("git").join("bridge")).unwrap();
    omo()
        .args(["op", "expire", "--keep", "0", "--repo"])
        .arg(&store)
        .assert()
        .success();
    omo()
        .args(["gc", "--grace", "0", "--repo"])
        .arg(&store)
        .assert()
        .success();
    omo()
        .args(["git", "bridge"])
        .arg(&fresh)
        .arg("--repo")
        .arg(&store)
        .assert()
        .success();
    let files = git(&fresh, &["ls-tree", "-r", "--name-only", "omo/trunk"]);
    assert!(
        files.contains("pilot.rs") && files.contains("lib/c.rs"),
        "{files}"
    );
    git(&fresh, &["fsck", "--no-dangling"]);
}
