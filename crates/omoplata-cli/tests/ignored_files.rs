//! `.gitignore` in workspaces (ADR-0030): ignored files never land, files that
//! are already tracked keep landing, and `omo switch` leaves ignored files on
//! disk.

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

fn stdout(root: &Path, args: &[&str]) -> String {
    let out = omo(root, args).success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// A repository with one empty workspace, `w1`.
fn repo_with_workspace() -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    Command::cargo_bin("omo")
        .unwrap()
        .arg("init")
        .arg(dir.path())
        .assert()
        .success();
    let wc = dir.path().join("wc-w1");
    add_workspace(dir.path(), "w1", &[]);
    (dir, wc)
}

fn add_workspace(root: &Path, name: &str, extra: &[&str]) {
    let wc = root.join(format!("wc-{name}"));
    let mut args = vec!["workspace", "add", name, wc.to_str().unwrap()];
    args.extend_from_slice(extra);
    omo(root, &args).success();
}

fn submit_and_land(root: &Path, change: &str, sub: &str) {
    omo(root, &["submit", sub, "--title", sub, change]).success();
    omo(root, &["land", sub]).success();
}

/// Every file path in the tree `ref_name` points at, with its content.
fn files_at(root: &Path, ref_name: &str) -> Vec<(String, String)> {
    let refs = stdout(root, &["ref", "list"]);
    let id = refs
        .lines()
        .find(|l| l.split_whitespace().any(|w| w == ref_name))
        .and_then(|l| l.split_whitespace().find(|w| w.starts_with("sha256:")))
        .unwrap_or_else(|| panic!("no ref {ref_name} in {refs}"))
        .to_owned();
    let repo = omoplata_store::Repository::open(root).unwrap();
    let mut out = Vec::new();
    walk(&repo, &id.parse().unwrap(), "", &mut out);
    out
}

fn walk(
    repo: &omoplata_store::Repository,
    id: &omoplata_store::ObjectId,
    prefix: &str,
    out: &mut Vec<(String, String)>,
) {
    match repo.read_object(id).unwrap() {
        omoplata_store::Object::Blob(b) => out.push((
            prefix.trim_end_matches('/').to_owned(),
            String::from_utf8_lossy(b.bytes()).into_owned(),
        )),
        omoplata_store::Object::Conflict(file) => {
            out.push((prefix.trim_end_matches('/').to_owned(), file.render()));
        }
        omoplata_store::Object::Tree(t) => {
            for e in t.entries() {
                walk(repo, &e.id, &format!("{prefix}{}/", e.name), out);
            }
        }
    }
}

fn paths_at(root: &Path, ref_name: &str) -> Vec<String> {
    files_at(root, ref_name)
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

#[test]
fn build_output_never_lands() {
    let (dir, wc) = repo_with_workspace();
    write(&wc, ".gitignore", "target\n");
    write(&wc, "src/lib.rs", "fn a() {}\n");
    write(&wc, "target/debug/omo", "binary");
    write(&wc, "crates/x/target/out.o", "object");
    submit_and_land(dir.path(), "ws/w1", "s1");

    let expected = [".gitignore", "src/lib.rs"];
    assert_eq!(paths_at(dir.path(), "ws/w1"), expected);
    assert_eq!(paths_at(dir.path(), "reconciled/trunk"), expected);
}

#[test]
fn a_tracked_file_keeps_landing_after_a_rule_ignores_it() {
    let (dir, wc) = repo_with_workspace();
    write(&wc, "gen/schema.rs", "fn v1() {}\n");
    submit_and_land(dir.path(), "ws/w1", "s1");

    write(&wc, ".gitignore", "gen/\n");
    write(&wc, "gen/schema.rs", "fn v2() {}\n");
    write(&wc, "gen/new.rs", "fn new() {}\n");
    submit_and_land(dir.path(), "ws/w1", "s2");

    let trunk = files_at(dir.path(), "reconciled/trunk");
    assert_eq!(
        trunk,
        [
            (".gitignore".to_owned(), "gen/\n".to_owned()),
            ("gen/schema.rs".to_owned(), "fn v2() {}\n".to_owned()),
        ]
    );

    // A workspace started from trunk tracks it too.
    add_workspace(dir.path(), "w2", &["--from", "trunk"]);
    let wc2 = dir.path().join("wc-w2");
    write(&wc2, "gen/schema.rs", "fn v3() {}\n");
    omo(dir.path(), &["stack", "--workspace", "w2"]).success();
    assert!(files_at(dir.path(), "ws/w2")
        .contains(&("gen/schema.rs".to_owned(), "fn v3() {}\n".to_owned())));
}

#[test]
fn switch_keeps_ignored_files_and_is_not_blocked_by_them() {
    let (dir, wc) = repo_with_workspace();
    write(&wc, ".gitignore", "target\n.env\n");
    write(&wc, "mine.rs", "fn mine() {}\n");
    omo(dir.path(), &["stack", "--workspace", "w1"]).success();

    add_workspace(dir.path(), "w2", &["--from", "ws/w1"]);
    let wc2 = dir.path().join("wc-w2");
    std::fs::remove_file(wc2.join("mine.rs")).unwrap();
    write(&wc2, "theirs.rs", "fn theirs() {}\n");
    omo(dir.path(), &["stack", "--workspace", "w2"]).success();

    // Only ignored files changed, so the workspace is clean and can switch.
    write(&wc, ".env", "SECRET=1");
    write(&wc, "target/debug/omo", "binary");
    write(&wc, "crates/new/target/out.o", "object");
    omo(dir.path(), &["switch", "ws/w2", "--workspace", "w1"]).success();

    assert!(!wc.join("mine.rs").exists());
    assert!(wc.join("theirs.rs").exists());
    assert_eq!(
        std::fs::read_to_string(wc.join(".env")).unwrap(),
        "SECRET=1"
    );
    assert!(wc.join("target/debug/omo").exists());
    assert!(wc.join("crates/new/target/out.o").exists());

    // And it is clean afterwards: switching back needs no --force.
    omo(dir.path(), &["switch", "w1", "--workspace", "w1"]).success();
    omo(dir.path(), &["switch", "ws/w1", "--workspace", "w1"]).success();
    assert!(wc.join("mine.rs").exists());

    // A real edit still blocks a switch.
    write(&wc, "mine.rs", "fn edited() {}\n");
    omo(dir.path(), &["switch", "ws/w2", "--workspace", "w1"])
        .failure()
        .stderr(predicate::str::contains("uncommitted edits"));
}
