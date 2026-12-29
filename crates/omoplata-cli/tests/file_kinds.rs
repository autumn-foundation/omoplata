//! Executable bits and symlinks, end to end through `omo` (ADR-0031): import,
//! checkout, edit, land and bridge all keep them, and repositories written before
//! omo recorded them still work. Guarded on `git` being on PATH.
#![cfg(unix)]

use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use assert_cmd::Command;
use omoplata_store::{EntryKind, Object, ObjectId, Repository, Tree};
use predicates::prelude::*;

const LINK: &str = "120000";
const EXEC: &str = "100755";
const PLAIN: &str = "100644";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .args(["-c", "user.email=test@omoplata.dev"])
        .args(["-c", "user.name=Omoplata Test"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o100 != 0
}

fn relink(path: &Path, target: &str) {
    let _ = std::fs::remove_file(path);
    symlink(target, path).unwrap();
}

/// A git repository with an executable, a symlink to a file, one to a directory,
/// a dangling one and a binary file, next to an empty omo store.
struct Fixture {
    dir: tempfile::TempDir,
    git: PathBuf,
    store: PathBuf,
}

impl Fixture {
    /// `None` when git is not installed.
    fn new() -> Option<Self> {
        if StdCommand::new("git").arg("--version").output().is_err() {
            eprintln!("note: `git` not on PATH; skipping file kind test");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("git");
        std::fs::create_dir_all(repo.join("bin")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("bin/run.sh"), "#!/bin/sh\necho hi\n").unwrap();
        chmod(&repo.join("bin/run.sh"), 0o755);
        std::fs::write(repo.join("notes.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(repo.join("logo.png"), b"\x89PNG\xff\x00").unwrap();
        symlink("notes.txt", repo.join("link")).unwrap();
        symlink("bin", repo.join("tools")).unwrap();
        symlink("no/such/file", repo.join("dangling")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "start"]);
        let store = dir.path().join("store");
        let f = Self {
            dir,
            git: repo,
            store,
        };
        f.omo(&["init", f.store.to_str().unwrap()]).success();
        Some(f)
    }

    fn omo(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        let mut cmd = Command::cargo_bin("omo").unwrap();
        cmd.env("SOURCE_DATE_EPOCH", "1700000000").args(args);
        if args[0] != "init" {
            cmd.arg("--repo").arg(&self.store);
        }
        cmd.assert()
    }

    fn import(&self, extra: &[&str]) -> assert_cmd::assert::Assert {
        let mut args = vec!["git", "import", self.git.to_str().unwrap()];
        args.extend(extra);
        self.omo(&args)
    }

    fn bridge(&self) {
        self.omo(&["git", "bridge", self.git.to_str().unwrap()])
            .success();
        git(&self.git, &["fsck", "--no-dangling"]);
    }

    /// A new workspace holding trunk.
    fn workspace(&self, name: &str) -> PathBuf {
        let ws = self.dir.path().join(name);
        self.omo(&[
            "workspace",
            "add",
            name,
            ws.to_str().unwrap(),
            "--from",
            "trunk",
        ])
        .success();
        ws
    }

    /// Submit, approve and land workspace `name`'s change.
    fn land(&self, name: &str) -> assert_cmd::assert::Assert {
        let change = format!("ws/{name}");
        self.omo(&["submit", name, "--title", name, &change])
            .success();
        self.omo(&["approve", name]).success();
        self.omo(&["land", name])
    }

    /// `git ls-tree` mode of `path` on the bridged branch.
    fn mode(&self, path: &str) -> String {
        let line = git(&self.git, &["ls-tree", "omo/trunk", path]);
        line.split(' ').next().unwrap().to_owned()
    }

    fn content(&self, path: &str) -> String {
        git(&self.git, &["show", &format!("omo/trunk:{path}")])
    }

    /// Rewrite the store as an omo older than ADR-0031 would have left it: every
    /// tree id it mentions becomes the tree with all files recorded as plain.
    fn forget_kinds(&self) {
        let repo = Repository::open(&self.store).unwrap();
        let mut stack = vec![self.store.join(".omoplata")];
        while let Some(path) = stack.pop() {
            if path.is_dir() {
                if path.file_name().unwrap() != "objects" {
                    stack.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
                }
                continue;
            }
            let Ok(mut text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let ids: std::collections::BTreeSet<String> = text
                .match_indices("sha256:")
                .filter_map(|(i, _)| text.get(i..i + 71).map(str::to_owned))
                .collect();
            for id in ids {
                let old = without_kinds(&repo, &id.parse().unwrap());
                text = text.replace(&id, &old.to_string());
            }
            std::fs::write(&path, text).unwrap();
        }
    }
}

fn without_kinds(repo: &Repository, id: &ObjectId) -> ObjectId {
    let Object::Tree(tree) = repo.read_object(id).unwrap() else {
        return id.clone();
    };
    let mut old = Tree::new();
    for e in tree.entries() {
        let (kind, id) = match e.kind {
            EntryKind::Tree => (EntryKind::Tree, without_kinds(repo, &e.id)),
            _ => (EntryKind::Blob, e.id.clone()),
        };
        old.insert(e.name.as_str(), kind, id).unwrap();
    }
    repo.write_object(&Object::Tree(old)).unwrap()
}

#[test]
fn kinds_survive_import_checkout_edit_land_and_bridge() {
    let Some(f) = Fixture::new() else { return };
    f.import(&[]).success();
    let ws = f.workspace("w1");
    assert!(is_executable(&ws.join("bin/run.sh")));
    assert!(!is_executable(&ws.join("notes.txt")));
    for (link, target) in [
        ("link", "notes.txt"),
        ("tools", "bin"),
        ("dangling", "no/such/file"),
    ] {
        assert_eq!(
            std::fs::read_link(ws.join(link)).unwrap(),
            Path::new(target)
        );
    }

    // New ones of each, and a change to each existing one.
    std::fs::write(ws.join("bin/new.sh"), "#!/bin/sh\n").unwrap();
    chmod(&ws.join("bin/new.sh"), 0o755);
    symlink("bin/new.sh", ws.join("new-link")).unwrap();
    chmod(&ws.join("notes.txt"), 0o755);
    chmod(&ws.join("bin/run.sh"), 0o644);
    relink(&ws.join("link"), "logo.png");
    // A directory symlink becomes a directory, and a file a symlink.
    std::fs::remove_file(ws.join("tools")).unwrap();
    std::fs::create_dir(ws.join("tools")).unwrap();
    std::fs::write(ws.join("tools/t"), "t\n").unwrap();
    f.land("w1").success();

    // The next workspace gets all of it.
    let ws2 = f.workspace("w2");
    assert!(is_executable(&ws2.join("bin/new.sh")));
    assert!(is_executable(&ws2.join("notes.txt")));
    assert!(!is_executable(&ws2.join("bin/run.sh")));
    assert_eq!(
        std::fs::read_link(ws2.join("new-link")).unwrap(),
        Path::new("bin/new.sh")
    );
    assert!(ws2.join("tools/t").is_file());
    // A binary file reaches the reconciled head too.
    assert_eq!(
        std::fs::read(ws2.join("logo.png")).unwrap(),
        b"\x89PNG\xff\x00"
    );

    f.bridge();
    for (path, mode) in [
        ("bin/new.sh", EXEC),
        ("notes.txt", EXEC),
        ("bin/run.sh", PLAIN),
        ("new-link", LINK),
        ("link", LINK),
        ("dangling", LINK),
        ("logo.png", PLAIN),
        ("tools/t", PLAIN),
    ] {
        assert_eq!(f.mode(path), mode, "{path}");
    }
    assert_eq!(f.content("link"), "logo.png");
    // Git sees exactly these paths change, and importing the result agrees.
    let changed = git(&f.git, &["diff", "--name-only", "main", "omo/trunk"]);
    assert_eq!(
        changed.lines().collect::<Vec<_>>(),
        [
            "bin/new.sh",
            "bin/run.sh",
            "link",
            "new-link",
            "notes.txt",
            "tools",
            "tools/t"
        ]
    );
    git(&f.git, &["merge", "-q", "--ff-only", "omo/trunk"]);
    f.import(&[])
        .success()
        .stdout(predicate::str::contains("already at the imported tip"));
}

#[test]
fn a_directory_can_become_a_symlink() {
    let Some(f) = Fixture::new() else { return };
    f.import(&[]).success();
    let ws = f.workspace("w1");
    std::fs::remove_file(ws.join("tools")).unwrap();
    std::fs::rename(ws.join("bin"), ws.join("tools")).unwrap();
    symlink("tools", ws.join("bin")).unwrap();
    f.land("w1").success();
    f.bridge();
    assert_eq!(f.mode("bin"), LINK);
    assert_eq!(f.mode("tools/run.sh"), EXEC);
}

#[test]
fn a_chmod_and_an_edit_landed_separately_both_survive() {
    let Some(f) = Fixture::new() else { return };
    f.import(&[]).success();
    let (a, b) = (f.workspace("a"), f.workspace("b"));
    chmod(&a.join("notes.txt"), 0o755);
    std::fs::write(b.join("notes.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    f.land("a").success();
    f.land("b").success();
    f.bridge();
    assert_eq!(f.mode("notes.txt"), EXEC);
    assert_eq!(f.content("notes.txt"), "one\ntwo\nthree\nfour");
}

#[test]
fn two_changes_to_one_symlink_or_binary_refuse_to_land() {
    let Some(f) = Fixture::new() else { return };
    f.import(&[]).success();
    let (a, b) = (f.workspace("a"), f.workspace("b"));
    for (ws, target, byte) in [(&a, "logo.png", 1), (&b, "bin/run.sh", 2)] {
        relink(&ws.join("link"), target);
        std::fs::write(ws.join("logo.png"), [0xff, byte]).unwrap();
    }
    std::fs::write(b.join("mergeable.txt"), "b\n").unwrap();
    f.land("a").success();
    f.land("b")
        .failure()
        .stderr(predicate::str::contains("link (symlink)"))
        .stderr(predicate::str::contains("logo.png (binary)"))
        .stderr(predicate::str::contains("nothing landed"));
    // The refused landing changed nothing, not even its mergeable file.
    f.bridge();
    assert_eq!(f.content("link"), "logo.png");
    assert_eq!(git(&f.git, &["ls-tree", "omo/trunk", "mergeable.txt"]), "");
}

#[test]
fn an_unreviewed_chmod_does_not_ride_along_on_a_backport() {
    let Some(f) = Fixture::new() else { return };
    f.import(&[]).success();
    f.omo(&["queue", "add", "release"]).success();
    let ws = f.workspace("w1");
    std::fs::write(ws.join("tool"), "#!/bin/sh\n").unwrap();
    f.land("w1").success();
    // The approval covered a plain file.
    chmod(&ws.join("tool"), 0o755);
    f.omo(&["stack", "--workspace", "w1"]).success();
    f.omo(&["backport", "w1", "--to", "release"])
        .failure()
        .stderr(predicate::str::contains("tool (file kind)"));
}

#[test]
fn a_validator_runs_against_real_kinds() {
    let Some(f) = Fixture::new() else { return };
    f.import(&[]).success();
    let check = "sh -c 'cd \"$0\"/sub-*/change-0 && test -x bin/run.sh && test -L link' {}";
    f.omo(&["queue", "add", "trunk", "--validate", check])
        .success();
    let ws = f.workspace("w1");
    std::fs::write(ws.join("notes.txt"), "edited\n").unwrap();
    f.land("w1").success();
}

#[test]
fn an_old_repository_still_bridges_without_losing_modes() {
    let Some(f) = Fixture::new() else { return };
    f.import(&[]).success();
    f.forget_kinds();
    // The old checkout: symlinks are text files, scripts are not executable.
    let ws = f.workspace("w1");
    assert!(!is_executable(&ws.join("bin/run.sh")));
    assert!(ws.join("link").is_file() && !ws.join("link").is_symlink());
    std::fs::write(ws.join("notes.txt"), "edited\n").unwrap();
    std::fs::write(ws.join("new.sh"), "#!/bin/sh\n").unwrap();
    chmod(&ws.join("new.sh"), 0o755);
    f.land("w1").success();
    f.bridge();
    for (path, mode) in [
        ("bin/run.sh", EXEC),
        ("link", LINK),
        ("tools", LINK),
        ("notes.txt", PLAIN),
        ("new.sh", EXEC),
    ] {
        assert_eq!(f.mode(path), mode, "{path}");
    }

    // Importing the published result brings the lost kinds back to trunk.
    git(&f.git, &["merge", "-q", "--ff-only", "omo/trunk"]);
    f.import(&[])
        .success()
        .stdout(predicate::str::contains("re-recorded from HEAD (git "));
    f.import(&[])
        .success()
        .stdout(predicate::str::contains("already at the imported tip"));
    let ws2 = f.workspace("w2");
    assert!(is_executable(&ws2.join("bin/run.sh")));
    assert!(ws2.join("link").is_symlink());

    // The old workspace never saw the kinds, so landing it again keeps them.
    std::fs::write(ws.join("bin/run.sh"), "#!/bin/sh\necho edited\n").unwrap();
    f.omo(&["submit", "again", "--title", "again", "ws/w1"])
        .success();
    f.omo(&["approve", "again"]).success();
    f.omo(&["land", "again"]).success();
    // And from now on a removed bit is a real change.
    chmod(&ws2.join("new.sh"), 0o644);
    f.land("w2").success();
    f.bridge();
    assert_eq!(f.mode("bin/run.sh"), EXEC);
    assert_eq!(f.content("bin/run.sh"), "#!/bin/sh\necho edited");
    assert_eq!(f.mode("link"), LINK);
    assert_eq!(f.mode("new.sh"), PLAIN);
}

#[test]
fn an_old_repository_merges_diverged_git_work_without_losing_modes() {
    let Some(f) = Fixture::new() else { return };
    f.import(&[]).success();
    f.forget_kinds();
    let ws = f.workspace("w1");
    std::fs::write(ws.join("omo.txt"), "omo\n").unwrap();
    f.land("w1").success();

    std::fs::write(f.git.join("git.sh"), "#!/bin/sh\n").unwrap();
    chmod(&f.git.join("git.sh"), 0o755);
    chmod(&f.git.join("notes.txt"), 0o755);
    git(&f.git, &["add", "-A"]);
    git(&f.git, &["commit", "-q", "-m", "git side"]);
    f.import(&["--merge"])
        .success()
        .stdout(predicate::str::contains("trunk: merged HEAD"));

    let ws2 = f.workspace("w2");
    assert!(is_executable(&ws2.join("bin/run.sh")));
    assert!(ws2.join("link").is_symlink());
    f.bridge();
    for (path, mode) in [
        ("bin/run.sh", EXEC),
        ("link", LINK),
        ("notes.txt", EXEC),
        ("git.sh", EXEC),
        ("omo.txt", PLAIN),
    ] {
        assert_eq!(f.mode(path), mode, "{path}");
    }
}

#[test]
fn a_file_left_by_a_killed_omo_is_gone_after_the_next_snapshot() {
    // Issue #87: it stayed in the working copy for good.
    let dir = tempfile::tempdir().unwrap();
    let (root, wc) = (dir.path().join("repo"), dir.path().join("wc"));
    let omo = |args: &[&str]| {
        Command::cargo_bin("omo")
            .unwrap()
            .args(args)
            .args(["--repo", root.to_str().unwrap()])
            .assert()
            .success();
    };
    Command::cargo_bin("omo")
        .unwrap()
        .args(["init", root.to_str().unwrap()])
        .assert()
        .success();
    std::fs::create_dir(&wc).unwrap();
    std::fs::write(wc.join("a.txt"), "a\n").unwrap();
    let left = wc.join(".omo-mode-probe-4242-0");
    std::fs::write(&left, "").unwrap();
    omo(&["workspace", "add", "w", wc.to_str().unwrap()]);
    omo(&["stack", "--workspace", "w"]);
    assert!(!left.exists());
    assert_eq!(std::fs::read_to_string(wc.join("a.txt")).unwrap(), "a\n");
}
