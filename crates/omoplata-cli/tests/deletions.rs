//! `omo land` carries deletions (ADR-0034): a file the workspace held and no
//! longer has leaves the queue's head, and a file it never held stays.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};
use tempfile::{tempdir, TempDir};

fn omo(root: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("omo")
        .unwrap()
        .args(args)
        .arg("--repo")
        .arg(root)
        .assert()
}

fn ok(root: &Path, args: &[&str]) -> String {
    let out = omo(root, args).success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn rm(dir: &Path, rel: &str) {
    std::fs::remove_file(dir.join(rel)).unwrap();
}

/// Register workspace `name` in a new directory.
fn add(root: &Path, name: &str, extra: &[&str]) -> PathBuf {
    let wc = (0..)
        .map(|n| root.join(format!("wc-{name}-{n}")))
        .find(|p| !p.exists())
        .unwrap();
    let mut args = vec!["workspace", "add", name, wc.to_str().unwrap()];
    args.extend(extra);
    ok(root, &args);
    wc
}

fn from_trunk(root: &Path, name: &str) -> PathBuf {
    add(root, name, &["--from", "trunk"])
}

fn submit(root: &Path, name: &str) {
    ok(
        root,
        &["submit", name, "--title", name, &format!("ws/{name}")],
    );
}

fn try_land(root: &Path, name: &str) -> assert_cmd::assert::Assert {
    submit(root, name);
    omo(root, &["land", name])
}

fn land(root: &Path, name: &str) {
    try_land(root, name).success();
}

fn read_all(dir: &Path, prefix: &str, out: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = format!("{prefix}{}", entry.file_name().to_str().unwrap());
        if entry.path().is_dir() {
            read_all(&entry.path(), &format!("{path}/"), out);
        } else {
            out.push((path, std::fs::read_to_string(entry.path()).unwrap()));
        }
    }
    out.sort();
}

/// `path=content` for every file on `queue`'s head, as a new workspace gets it.
fn head(root: &Path, queue: &str) -> Vec<String> {
    let wc = tempdir().unwrap();
    let dir = wc.path().join("w");
    let args = ["workspace", "add", "probe", dir.to_str().unwrap()];
    ok(root, &[&args[..], &["--from", queue]].concat());
    ok(root, &["workspace", "remove", "probe"]);
    let mut files = Vec::new();
    read_all(&dir, "", &mut files);
    files
        .into_iter()
        .map(|(p, c)| format!("{p}={}", c.trim_end()))
        .collect()
}

fn status(root: &Path, name: &str) -> String {
    let out = Command::cargo_bin("omo")
        .unwrap()
        .arg("status")
        .arg(root)
        .args(["--workspace", name])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).unwrap()
}

/// Trunk holds `keep`, `old` and `sub/deep`.
fn repo() -> TempDir {
    let dir = tempdir().unwrap();
    let root = dir.path();
    Command::cargo_bin("omo")
        .unwrap()
        .arg("init")
        .arg(root)
        .assert()
        .success();
    let seed = add(root, "seed", &[]);
    write(&seed, "keep", "k\n");
    write(&seed, "old", "1\n2\n3\n");
    write(&seed, "sub/deep", "d\n");
    land(root, "seed");
    dir
}

#[test]
fn a_deleted_file_leaves_trunk() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    rm(&wc, "old");
    assert!(status(root, "dev").contains("D old"));
    submit(root, "dev");
    let out = ok(root, &["land", "dev", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        json["reconciled"]["deleted_files"],
        serde_json::json!(["old"])
    );
    assert_eq!(head(root, "trunk"), ["keep=k", "sub/deep=d"]);
    assert!(status(root, "dev").contains("no changes"));

    // Landing it again changes nothing.
    omo(root, &["land", "dev"])
        .success()
        .stderr(predicate::str::contains("deleted").not());
    assert_eq!(head(root, "trunk"), ["keep=k", "sub/deep=d"]);
}

#[test]
fn directories_renames_and_kind_swaps_land() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    std::fs::remove_dir_all(wc.join("sub")).unwrap();
    write(&wc, "sub", "now a file\n");
    std::fs::rename(wc.join("old"), wc.join("new")).unwrap();
    submit(root, "dev");
    omo(root, &["land", "dev"])
        .success()
        .stderr(predicate::str::contains("2 file(s) deleted: old, sub/deep"));
    assert_eq!(
        head(root, "trunk"),
        ["keep=k", "new=1\n2\n3", "sub=now a file"]
    );
}

#[test]
fn a_deletion_after_an_earlier_landing_lands_too() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    write(&wc, "mine", "m\n");
    land(root, "dev");
    rm(&wc, "mine");
    rm(&wc, "old");
    land(root, "dev");
    assert_eq!(head(root, "trunk"), ["keep=k", "sub/deep=d"]);
}

#[test]
fn files_a_workspace_never_held_stay() {
    let dir = repo();
    let root = dir.path();
    let wc = add(root, "empty", &[]);
    write(&wc, "a", "a\n");
    write(&wc, "b", "b\n");
    land(root, "empty");
    let seeded = ["keep=k", "old=1\n2\n3", "sub/deep=d"];
    assert_eq!(
        head(root, "trunk"),
        [&["a=a", "b=b"][..], &seeded[..]].concat()
    );
    // Only its own file goes.
    rm(&wc, "a");
    land(root, "empty");
    assert_eq!(head(root, "trunk"), [&["b=b"][..], &seeded[..]].concat());
}

#[test]
fn a_file_made_and_removed_between_landings_deletes_nothing() {
    let dir = repo();
    let root = dir.path();
    let wc = add(root, "empty", &[]);
    write(&wc, "mine", "m\n");
    ok(root, &["stack", "--workspace", "empty"]);
    write(&wc, "old", "scratch\n");
    ok(root, &["stack", "--workspace", "empty"]);
    rm(&wc, "old");
    // Status agrees with landing, before and after the snapshot.
    assert!(!status(root, "empty").contains("D old"));
    land(root, "empty");
    assert_eq!(
        head(root, "trunk"),
        ["keep=k", "mine=m", "old=1\n2\n3", "sub/deep=d"]
    );
}

#[test]
fn a_file_landed_by_others_meanwhile_stays() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    let other = from_trunk(root, "other");
    write(&other, "theirs", "t\n");
    land(root, "other");
    rm(&wc, "old");
    land(root, "dev");
    assert_eq!(head(root, "trunk"), ["keep=k", "sub/deep=d", "theirs=t"]);
    // `other` still has its unedited copy of `old`, which must not revive it.
    write(&other, "theirs", "t2\n");
    land(root, "other");
    assert_eq!(head(root, "trunk"), ["keep=k", "sub/deep=d", "theirs=t2"]);
    // Both sides deleting one file agree.
    rm(&other, "old");
    land(root, "other");
    assert_eq!(head(root, "trunk"), ["keep=k", "sub/deep=d", "theirs=t2"]);
}

#[test]
fn deleting_a_file_someone_else_edited_is_refused() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    let other = from_trunk(root, "other");
    write(&other, "old", "1\nTWO\n3\n");
    land(root, "other");
    rm(&wc, "old");
    write(&wc, "mine", "m\n");
    let before = head(root, "trunk");
    try_land(root, "dev")
        .code(2)
        .stderr(predicate::str::contains("old (modify/delete)"));
    assert_eq!(head(root, "trunk"), before);

    // Taking the new version lands; after that it can be deleted.
    write(&wc, "old", "1\nTWO\n3\n");
    land(root, "dev");
    rm(&wc, "old");
    land(root, "dev");
    assert_eq!(head(root, "trunk"), ["keep=k", "mine=m", "sub/deep=d"]);
}

#[test]
fn editing_a_file_someone_else_deleted_is_refused() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    let other = from_trunk(root, "other");
    rm(&other, "old");
    land(root, "other");
    write(&wc, "old", "1\nTWO\n3\n");
    try_land(root, "dev")
        .code(2)
        .stderr(predicate::str::contains("old (modify/delete)"));
    assert_eq!(head(root, "trunk"), ["keep=k", "sub/deep=d"]);
    // Giving the file up lands the rest.
    rm(&wc, "old");
    write(&wc, "mine", "m\n");
    land(root, "dev");
    assert_eq!(head(root, "trunk"), ["keep=k", "mine=m", "sub/deep=d"]);
}

/// `omo workspace remove dev` then `add dev` reuses the change id `ws/dev`, but
/// the new directory never held what the old one landed.
#[test]
fn a_workspace_name_used_again_starts_over() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    write(&wc, "mine", "m\n");
    land(root, "dev");
    ok(root, &["workspace", "remove", "dev"]);

    let wc = add(root, "dev", &[]);
    assert!(!status(root, "dev").contains("D "));
    write(&wc, "only", "o\n");
    assert!(!status(root, "dev").contains("D "));
    land(root, "dev");
    let all = ["keep=k", "mine=m", "old=1\n2\n3", "only=o", "sub/deep=d"];
    assert_eq!(head(root, "trunk"), all);
    // From here on it is an ordinary landed change.
    rm(&wc, "only");
    land(root, "dev");
    ok(root, &["workspace", "remove", "dev"]);

    // Started from trunk, it holds what landed since the first `dev` too, and
    // edits merge against that and not against the first `dev`'s old copy.
    let other = from_trunk(root, "other");
    write(&other, "old", "1\nTWO\n3\n");
    write(&other, "theirs", "t\n");
    land(root, "other");
    let wc = from_trunk(root, "dev");
    assert!(status(root, "dev").contains("no changes"));
    write(&wc, "old", "1\nZWEI\n3\n");
    rm(&wc, "theirs");
    land(root, "dev");
    assert_eq!(
        head(root, "trunk"),
        ["keep=k", "mine=m", "old=1\nZWEI\n3", "sub/deep=d"]
    );
}

/// Registering a directory again keeps its files and what it diffs from: it is
/// neither empty nor up to date with trunk.
#[test]
fn a_directory_registered_again_carries_on() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    write(&wc, "mine", "m\n");
    land(root, "dev");
    let other = from_trunk(root, "other");
    write(&other, "keep", "k2\n");
    land(root, "other");

    ok(root, &["workspace", "remove", "dev"]);
    // Gone before the directory is registered again, so it may never have been
    // there.
    std::fs::remove_dir_all(wc.join("sub")).unwrap();
    ok(root, &["workspace", "add", "dev", wc.to_str().unwrap()]);
    assert!(status(root, "dev").contains("no changes"));
    ok(root, &["stack", "--workspace", "dev"]);
    rm(&wc, "old");
    assert!(status(root, "dev").contains("D old"));
    land(root, "dev");
    assert_eq!(head(root, "trunk"), ["keep=k2", "mine=m", "sub/deep=d"]);
}

#[test]
fn an_expired_op_log_still_knows_what_was_held() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    let sparse = add(root, "sparse", &[]);
    write(&sparse, "s", "s\n");
    ok(root, &["stack", "--workspace", "sparse"]);
    rm(&wc, "old");
    ok(root, &["stack", "--workspace", "dev"]);
    ok(root, &["op", "expire", "--keep", "0"]);
    assert!(status(root, "dev").contains("D old"));
    land(root, "dev");
    land(root, "sparse");
    assert_eq!(head(root, "trunk"), ["keep=k", "s=s", "sub/deep=d"]);
}

#[test]
fn a_deletion_right_after_switching_to_a_fetched_change_lands() {
    let origin = repo();
    let dir = tempdir().unwrap();
    let root = dir.path();
    Command::cargo_bin("omo")
        .unwrap()
        .arg("init")
        .arg(root)
        .assert()
        .success();
    ok(
        root,
        &["remote", "add", "origin", origin.path().to_str().unwrap()],
    );
    ok(root, &["fetch", "origin"]);
    let base = add(root, "base", &["--from", "origin/ws/seed"]);
    write(&base, "local", "l\n");
    land(root, "base");

    let wc = add(root, "w", &[]);
    ok(root, &["switch", "origin/ws/seed", "--workspace", "w"]);
    rm(&wc, "old");
    ok(root, &["submit", "s", "--title", "s", "ws/seed"]);
    ok(root, &["land", "s"]);
    assert_eq!(head(root, "trunk"), ["keep=k", "local=l", "sub/deep=d"]);
}

#[test]
fn a_named_queue_and_a_backport_take_the_deletion() {
    let dir = repo();
    let root = dir.path();
    ok(root, &["queue", "add", "rel"]);
    ok(root, &["land", "seed", "--queue", "rel"]);
    let wc = from_trunk(root, "dev");
    rm(&wc, "old");
    land(root, "dev");
    assert_eq!(
        head(root, "rel"),
        ["keep=k", "old=1\n2\n3", "sub/deep=d"],
        "only trunk landed it"
    );
    ok(root, &["backport", "dev", "--to", "rel"]);
    assert_eq!(head(root, "rel"), ["keep=k", "sub/deep=d"]);
}

/// `dev` lands a file of its own, `new`, on trunk. `rel` holds what `seed` landed.
fn dev_lands_a_new_file(root: &Path) -> PathBuf {
    ok(root, &["queue", "add", "rel"]);
    ok(root, &["land", "seed", "--queue", "rel"]);
    let wc = from_trunk(root, "dev");
    write(&wc, "new", "n\n");
    land(root, "dev");
    wc
}

#[test]
fn a_backport_refuses_a_deletion_nobody_reviewed() {
    // `backported`: whether the reviewed file already reached the other queue.
    for backported in [false, true] {
        let dir = repo();
        let root = dir.path();
        let wc = dev_lands_a_new_file(root);
        if backported {
            ok(root, &["backport", "dev", "--to", "rel"]);
        }
        let before = head(root, "rel");
        rm(&wc, "new");
        ok(root, &["stack", "--workspace", "dev"]);
        omo(root, &["backport", "dev", "--to", "rel"])
            .failure()
            .stderr(predicate::str::contains("new (whole file)"));
        assert_eq!(head(root, "rel"), before, "a refusal changes nothing");
        // Landing the deletion is its review, so the backport then takes it.
        land(root, "dev");
        ok(root, &["backport", "dev", "--to", "rel"]);
        assert_eq!(head(root, "rel"), ["keep=k", "old=1\n2\n3", "sub/deep=d"]);
    }
}

#[test]
fn a_backport_carries_past_a_deletion_that_landed() {
    let dir = repo();
    let root = dir.path();
    let wc = dev_lands_a_new_file(root);
    let other = from_trunk(root, "other");
    rm(&other, "new");
    land(root, "other");
    rm(&wc, "new");
    ok(root, &["stack", "--workspace", "dev"]);
    ok(root, &["backport", "dev", "--to", "rel"]);
    assert_eq!(head(root, "rel"), ["keep=k", "old=1\n2\n3", "sub/deep=d"]);
}

#[test]
fn the_queue_runner_lands_deletions_in_a_batch() {
    let dir = repo();
    let root = dir.path();
    let a = from_trunk(root, "a");
    let b = from_trunk(root, "b");
    rm(&a, "old");
    rm(&b, "sub/deep");
    write(&b, "new", "n\n");
    for name in ["a", "b"] {
        submit(root, name);
        ok(root, &["queue", "enqueue", name]);
    }
    ok(root, &["queue", "run", "--batch", "2"]);
    assert_eq!(head(root, "trunk"), ["keep=k", "new=n"]);
}

/// The authority sees only the pushed tree, so it cannot tell a deleted file
/// from one the pusher never had. It keeps the file and the pusher is told.
#[test]
fn a_push_says_which_deletions_it_does_not_carry() {
    let origin = repo();
    let dir = repo();
    let root = dir.path();
    let target = origin.path().to_str().unwrap();
    let wc = from_trunk(root, "dev");
    rm(&wc, "old");
    submit(root, "dev");
    omo(root, &["push", target, "dev"])
        .success()
        .stderr(predicate::str::contains("does not carry").and(predicate::str::contains("old")));
    let all = ["keep=k", "old=1\n2\n3", "sub/deep=d"];
    assert_eq!(head(origin.path(), "trunk"), all);

    // A sparse change whose name the authority has already landed must not
    // delete what that one held.
    let sparse = add(root, "seed2", &[]);
    write(&sparse, "s", "s\n");
    ok(root, &["submit", "p", "--title", "p", "ws/seed2"]);
    let held = from_trunk(origin.path(), "seed2");
    write(&held, "h", "h\n");
    land(origin.path(), "seed2");
    omo(root, &["push", target, "p"])
        .success()
        .stderr(predicate::str::contains("does not carry").not());
    assert_eq!(
        head(origin.path(), "trunk"),
        ["h=h", "keep=k", "old=1\n2\n3", "s=s", "sub/deep=d"]
    );

    // On the authority, a workspace that checks the pushed change out holds it.
    let wc = add(origin.path(), "fix", &[]);
    ok(origin.path(), &["switch", "ws/seed2", "--workspace", "fix"]);
    ok(origin.path(), &["workspace", "remove", "seed2"]);
    rm(&wc, "s");
    ok(origin.path(), &["submit", "q", "--title", "q", "ws/seed2"]);
    ok(origin.path(), &["land", "q"]);
    assert_eq!(
        head(origin.path(), "trunk"),
        ["h=h", "keep=k", "old=1\n2\n3", "sub/deep=d"]
    );
}

#[test]
fn undoing_the_landing_brings_the_file_back() {
    let dir = repo();
    let root = dir.path();
    let wc = from_trunk(root, "dev");
    rm(&wc, "old");
    land(root, "dev");
    ok(root, &["op", "undo"]);
    assert_eq!(head(root, "trunk"), ["keep=k", "old=1\n2\n3", "sub/deep=d"]);
}
