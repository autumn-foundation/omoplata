//! `omo status` and workspace `omo diff` (ADR-0033): both report the working
//! copy against the base landing would merge the change from.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};
use tempfile::{tempdir, TempDir};

fn bin() -> Command {
    Command::cargo_bin("omo").unwrap()
}

/// Run `omo <args> --repo <root>`, which must succeed, and return its stdout.
fn omo(root: &Path, args: &[&str]) -> String {
    let out = bin()
        .args(args)
        .arg("--repo")
        .arg(root)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).unwrap()
}

/// `omo status <root> <extra>`: status takes the repository positionally.
fn status(root: &Path, extra: &[&str]) -> String {
    let out = bin()
        .arg("status")
        .arg(root)
        .args(extra)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).unwrap()
}

/// The `  M path` lines of a status.
fn changed(status: &str) -> Vec<&str> {
    status
        .lines()
        .filter_map(|l| l.strip_prefix("  "))
        .filter(|l| ["A ", "M ", "D "].iter().any(|p| l.starts_with(p)))
        .collect()
}

fn write(dir: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn add_workspace(root: &Path, name: &str, extra: &[&str]) -> PathBuf {
    let wc = root.join(format!("wc-{name}"));
    let mut args = vec!["workspace", "add", name, wc.to_str().unwrap()];
    args.extend_from_slice(extra);
    omo(root, &args);
    wc
}

fn land(root: &Path, change: &str, sub: &str) {
    omo(root, &["submit", sub, "--title", sub, change]);
    omo(root, &["land", sub]);
}

/// A repository whose trunk holds `lib.txt`, `old.txt` and `sub/deep.txt`, and
/// a workspace `dev` started from it.
fn repo_on_trunk() -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    bin().arg("init").arg(dir.path()).assert().success();
    let seed = add_workspace(dir.path(), "seed", &[]);
    write(&seed, "lib.txt", "one\ntwo\nthree\n");
    write(&seed, "old.txt", "old\n");
    write(&seed, "sub/deep.txt", "deep\n");
    land(dir.path(), "ws/seed", "s-seed");
    omo(dir.path(), &["workspace", "remove", "seed"]);
    let wc = add_workspace(dir.path(), "dev", &["--from", "trunk"]);
    (dir, wc)
}

#[test]
fn a_fresh_workspace_has_no_changes() {
    let (dir, _wc) = repo_on_trunk();
    let out = status(dir.path(), &[]);
    assert!(out.contains("workspace dev (change ws/dev)"), "{out}");
    assert!(out.contains("no changes"), "{out}");
    assert_eq!(changed(&out), Vec::<&str>::new());
    assert_eq!(omo(dir.path(), &["diff"]), "");
}

#[test]
fn status_and_diff_show_added_modified_and_deleted_files() {
    let (dir, wc) = repo_on_trunk();
    write(&wc, "lib.txt", "one\nTWO\nthree\n");
    write(&wc, "sub/new.txt", "fresh\n");
    std::fs::remove_file(wc.join("old.txt")).unwrap();

    let out = status(dir.path(), &[]);
    assert_eq!(
        changed(&out),
        ["M lib.txt", "D old.txt", "A sub/new.txt"],
        "{out}"
    );
    assert!(out.contains("3 changed file(s)"), "{out}");
    assert!(out.contains("not in a snapshot yet"), "{out}");
    assert_eq!(
        omo(dir.path(), &["diff"]),
        "--- a/lib.txt\n+++ b/lib.txt\n@@ -2,1 +2,1 @@\n-two\n+TWO\n\
         --- a/old.txt\n+++ /dev/null\n@@ -1,1 +1,0 @@\n-old\n\
         --- /dev/null\n+++ b/sub/new.txt\n@@ -1,0 +1,1 @@\n+fresh\n"
    );
}

#[test]
fn a_snapshot_does_not_hide_the_change() {
    let (dir, wc) = repo_on_trunk();
    write(&wc, "lib.txt", "one\nTWO\nthree\n");
    omo(dir.path(), &["stack"]);
    let out = status(dir.path(), &[]);
    assert_eq!(changed(&out), ["M lib.txt"]);
    assert!(!out.contains("not in a snapshot yet"), "{out}");
    assert!(omo(dir.path(), &["diff"]).contains("+TWO"));
}

#[test]
fn a_landed_change_shows_only_what_came_after() {
    let (dir, wc) = repo_on_trunk();
    write(&wc, "lib.txt", "one\nTWO\nthree\n");
    land(dir.path(), "ws/dev", "s1");
    assert_eq!(changed(&status(dir.path(), &[])), Vec::<&str>::new());

    write(&wc, "old.txt", "newer\n");
    assert_eq!(changed(&status(dir.path(), &[])), ["M old.txt"]);
    assert!(!omo(dir.path(), &["diff"]).contains("TWO"));
}

#[test]
fn work_landed_by_others_is_not_shown_as_reverted() {
    let (dir, wc) = repo_on_trunk();
    let other = add_workspace(dir.path(), "other", &["--from", "trunk"]);
    write(&other, "theirs.txt", "theirs\n");
    write(&other, "lib.txt", "ONE\ntwo\nthree\n");
    land(dir.path(), "ws/other", "s-other");

    write(&wc, "mine.txt", "mine\n");
    let out = status(dir.path(), &["--workspace", "dev"]);
    assert_eq!(changed(&out), ["A mine.txt"], "{out}");
}

#[test]
fn trunk_files_the_workspace_never_held_are_not_deletions() {
    let (dir, _wc) = repo_on_trunk();
    let empty = add_workspace(dir.path(), "empty", &[]);
    write(&empty, "mine.txt", "mine\n");
    let args = ["--workspace", "empty"];
    for _ in 0..2 {
        let out = status(dir.path(), &args);
        assert_eq!(changed(&out), ["A mine.txt"], "{out}");
        assert!(
            out.contains("3 file(s) on trunk are not known to have been in this workspace"),
            "{out}"
        );
        assert!(!omo(dir.path(), &["diff", "--workspace", "empty"]).contains("old.txt"));
        // The same holds once the change has a snapshot.
        omo(dir.path(), &["stack", "--workspace", "empty"]);
    }
}

#[test]
fn ignored_files_are_left_out() {
    let (dir, wc) = repo_on_trunk();
    write(&wc, ".gitignore", "target/\n");
    write(&wc, "target/out.bin", "junk");
    assert_eq!(changed(&status(dir.path(), &[])), ["A .gitignore"]);
    assert!(!omo(dir.path(), &["diff"]).contains("out.bin"));
}

#[test]
fn status_and_diff_record_nothing_in_the_op_log() {
    let (dir, wc) = repo_on_trunk();
    write(&wc, "lib.txt", "edited\n");
    let log = dir.path().join(".omoplata/oplog.jsonl");
    let before = std::fs::read(&log).unwrap();
    status(dir.path(), &[]);
    omo(dir.path(), &["diff"]);
    assert_eq!(std::fs::read(&log).unwrap(), before);
}

#[test]
fn binary_empty_and_unterminated_files_are_visible_in_a_diff() {
    let (dir, wc) = repo_on_trunk();
    write(&wc, "blob.bin", [0u8, 159, 146, 150]);
    write(&wc, "empty.txt", "");
    write(&wc, "old.txt", "old");
    let out = omo(dir.path(), &["diff"]);
    assert!(
        out.contains("--- /dev/null\n+++ b/blob.bin\nBinary files differ\n"),
        "{out}"
    );
    assert!(
        out.contains("--- /dev/null\n+++ b/empty.txt\n--- a/old.txt"),
        "{out}"
    );
    assert!(out.contains("+++ b/old.txt\n@@ "), "{out}");
}

#[test]
fn a_file_replaced_by_a_directory_is_a_delete_and_an_add() {
    let (dir, wc) = repo_on_trunk();
    std::fs::remove_file(wc.join("old.txt")).unwrap();
    write(&wc, "old.txt/inner.txt", "x\n");
    std::fs::create_dir(wc.join("hollow")).unwrap();
    assert_eq!(
        changed(&status(dir.path(), &[])),
        ["A hollow/", "D old.txt", "A old.txt/inner.txt"]
    );
}

#[test]
fn queue_picks_the_base() {
    let (dir, _wc) = repo_on_trunk();
    omo(dir.path(), &["queue", "add", "rel"]);
    let rel = add_workspace(dir.path(), "fix", &["--from", "trunk"]);
    write(&rel, "fix.txt", "fix\n");
    omo(dir.path(), &["submit", "s-fix", "--title", "fix", "ws/fix"]);
    omo(dir.path(), &["land", "s-fix", "--queue", "rel"]);
    // Landed on `rel`, still outstanding on trunk.
    let on = |q| status(dir.path(), &["--workspace", "fix", "--queue", q]);
    assert_eq!(changed(&on("rel")), Vec::<&str>::new());
    assert_eq!(changed(&on("trunk")), ["A fix.txt"]);
    bin()
        .arg("status")
        .arg(dir.path())
        .args(["--queue", "nope"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("nope"));
}

#[test]
fn an_expired_authoring_base_falls_back_to_the_last_snapshot() {
    let (dir, wc) = repo_on_trunk();
    let log = dir.path().join(".omoplata/oplog.jsonl");
    omo(dir.path(), &["op", "expire", "--keep", "0"]);
    // Drop the views the checkpoint kept, as for a change revived after it.
    let text = std::fs::read_to_string(&log).unwrap();
    let mut line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    line["checkpoint"]["views"] = serde_json::json!({});
    std::fs::write(&log, format!("{line}\n")).unwrap();

    write(&wc, "lib.txt", "edited\n");
    let out = status(dir.path(), &[]);
    assert!(out.contains("expired"), "{out}");
    assert_eq!(changed(&out), ["M lib.txt"]);
}

#[test]
fn status_lists_every_workspace_when_none_is_chosen() {
    let (dir, wc) = repo_on_trunk();
    let gone = add_workspace(dir.path(), "gone", &["--from", "trunk"]);
    std::fs::remove_dir_all(gone).unwrap();
    write(&wc, "a.txt", "a\n");
    let out = status(dir.path(), &[]);
    assert!(out.contains("workspace dev"), "{out}");
    assert!(out.contains("workspace gone"), "{out}");
    assert!(out.contains("is missing"), "{out}");
    assert_eq!(changed(&out), ["A a.txt"], "a missing directory is no edit");

    // Inside a workspace, only that one is shown.
    let out = bin()
        .current_dir(&wc)
        .arg("status")
        .arg(dir.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("workspace dev") && !out.contains("workspace gone"));

    // `omo diff` needs exactly one.
    bin()
        .args(["diff", "--repo"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("--workspace"));
}

#[test]
fn status_without_workspaces_says_how_to_add_one() {
    let dir = tempdir().unwrap();
    bin().arg("init").arg(dir.path()).assert().success();
    let out = status(dir.path(), &[]);
    assert!(out.contains("omo workspace add"), "{out}");
}

#[test]
fn diff_refuses_one_file_and_mixed_forms() {
    bin().args(["diff", "only.txt"]).assert().failure();
    bin()
        .args(["diff", "a.txt", "b.txt", "--workspace", "w"])
        .assert()
        .failure();
}

#[cfg(unix)]
#[test]
fn executable_bits_and_symlinks_are_shown() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (dir, wc) = repo_on_trunk();
    let exec = || std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(wc.join("lib.txt"), exec()).unwrap();
    symlink("lib.txt", wc.join("link")).unwrap();
    write(&wc, "run.sh", "#!/bin/sh\n");
    std::fs::set_permissions(wc.join("run.sh"), exec()).unwrap();
    assert_eq!(
        changed(&status(dir.path(), &[])),
        [
            "M lib.txt (blob to exec)",
            "A link (symlink)",
            "A run.sh (exec)"
        ]
    );
    let out = omo(dir.path(), &["diff"]);
    assert!(
        out.starts_with("--- a/lib.txt\n+++ b/lib.txt\nkind: blob to exec\n--- /dev/null\n"),
        "a mode change has no line diff: {out}"
    );
    assert!(out.contains("kind: symlink\n@@"), "{out}");
}

#[test]
fn resolving_a_conflicted_file_is_shown_against_its_markers() {
    let (dir, _wc) = repo_on_trunk();
    let edit = |name: &str, text: &str| {
        let wc = add_workspace(dir.path(), name, &["--from", "trunk"]);
        write(&wc, "lib.txt", format!("one\n{text}\nthree\n"));
    };
    edit("a", "A");
    edit("b", "B");
    land(dir.path(), "ws/a", "sa");
    omo(dir.path(), &["submit", "sb", "--title", "sb", "ws/b"]);
    omo(dir.path(), &["land", "sb"]);

    let fix = add_workspace(dir.path(), "fix", &["--from", "trunk"]);
    let args = ["--workspace", "fix"];
    assert_eq!(changed(&status(dir.path(), &args)), Vec::<&str>::new());
    write(&fix, "lib.txt", "one\nAB\nthree\n");
    assert_eq!(
        changed(&status(dir.path(), &args)),
        ["M lib.txt (conflict to blob)"]
    );
    let out = omo(dir.path(), &["diff", "--workspace", "fix"]);
    assert!(out.contains("-<<<<<<<") && out.contains("+AB"), "{out}");
}

/// Repositories from before `reconciled/<queue>` heads have only landed refs.
#[test]
fn without_a_merged_head_the_landed_changes_are_the_base() {
    let (dir, _wc) = repo_on_trunk();
    omo(dir.path(), &["workspace", "remove", "dev"]);
    let tip = omo(dir.path(), &["ref", "list"])
        .lines()
        .find_map(|l| l.strip_prefix("public/trunk/ws/seed ").map(str::to_owned))
        .unwrap();
    let dir2 = tempdir().unwrap();
    bin().arg("init").arg(dir2.path()).assert().success();
    let wc = add_workspace(dir2.path(), "w", &[]);
    write(&wc, "lib.txt", "one\ntwo\nthree\n");
    write(&wc, "old.txt", "old\n");
    write(&wc, "sub/deep.txt", "deep\n");
    omo(dir2.path(), &["stack"]);
    omo(dir2.path(), &["ref", "set", "public/trunk/ws/seed", &tip]);
    omo(dir2.path(), &["workspace", "remove", "w"]);
    let wc = add_workspace(dir2.path(), "x", &["--from", "ws/seed"]);
    write(&wc, "new.txt", "new\n");
    assert_eq!(changed(&status(dir2.path(), &[])), ["A new.txt"]);
}

#[test]
fn a_recorded_deletion_survives_op_log_expiry() {
    let (dir, wc) = repo_on_trunk();
    std::fs::remove_file(wc.join("old.txt")).unwrap();
    omo(dir.path(), &["stack"]);
    for _ in 0..2 {
        omo(dir.path(), &["op", "expire", "--keep", "0"]);
        omo(dir.path(), &["gc", "--grace", "0"]);
        assert_eq!(changed(&status(dir.path(), &[])), ["D old.txt"]);
    }

    // A checkpoint from before first snapshots were kept cannot say what the
    // workspace held. Landing then keeps the missing file, and status says so.
    let log = dir.path().join(".omoplata/oplog.jsonl");
    let text = std::fs::read_to_string(&log).unwrap();
    let mut line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    line["checkpoint"].as_object_mut().unwrap().remove("first");
    std::fs::write(&log, format!("{line}\n")).unwrap();
    let out = status(dir.path(), &[]);
    assert_eq!(changed(&out), Vec::<&str>::new());
    assert!(out.contains("1 file(s) on trunk are not known"), "{out}");
    land(dir.path(), "ws/dev", "s1");
    let again = add_workspace(dir.path(), "again", &["--from", "trunk"]);
    assert!(again.join("old.txt").exists());
}
