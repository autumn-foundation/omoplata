//! What `missing_objects` calls lost, with git building the repositories.

use std::path::{Path, PathBuf};
use std::process::Command;

use omoplata_git::{missing_objects, walk_loose, GitOid};
use tempfile::{tempdir, TempDir};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Two commits, a directory, an annotated tag on the first commit, a merge and
/// a submodule, all as loose objects.
fn source() -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let at = dir.path().join("src");
    std::fs::create_dir_all(at.join("sub")).unwrap();
    git(&at, &["init", "-q", "-b", "main"]);
    git(&at, &["config", "uploadpack.allowFilter", "true"]);
    git(&at, &["config", "gc.auto", "0"]);
    std::fs::write(at.join("a"), "one").unwrap();
    std::fs::write(at.join("sub/b"), "two").unwrap();
    git(&at, &["add", "."]);
    git(&at, &["commit", "-q", "-m", "1"]);
    git(&at, &["tag", "-a", "v1", "-m", "v1"]);
    git(&at, &["checkout", "-q", "-b", "side"]);
    std::fs::write(at.join("side"), "side").unwrap();
    git(&at, &["add", "."]);
    git(&at, &["commit", "-q", "-m", "side"]);
    git(&at, &["checkout", "-q", "main"]);
    std::fs::write(at.join("a"), "three").unwrap();
    let link = format!("160000,{},link", "1".repeat(40));
    git(&at, &["update-index", "--add", "--cacheinfo", &link]);
    git(&at, &["commit", "-q", "-am", "2"]);
    git(&at, &["merge", "-q", "--no-edit", "side"]);
    (dir, at)
}

fn missing(git_dir: &Path) -> Vec<GitOid> {
    let found = missing_objects(git_dir).unwrap().unwrap();
    found.into_iter().map(|object| object.oid).collect()
}

#[test]
fn each_lost_object_is_found_and_no_other() {
    let (_dir, at) = source();
    let git_dir = at.join(".git");
    assert_eq!(missing(&git_dir), []);
    let objects = walk_loose(&git_dir).unwrap();
    assert!(objects.len() > 12, "{}", objects.len());
    for (oid, _) in objects {
        let hex = oid.hex();
        let path = git_dir.join("objects").join(&hex[..2]).join(&hex[2..]);
        let aside = git_dir.join("aside");
        std::fs::rename(&path, &aside).unwrap();
        assert_eq!(missing(&git_dir), [oid], "{hex}");
        std::fs::rename(&aside, &path).unwrap();
    }
    git(&at, &["gc", "-q"]);
    assert_eq!(missing(&git_dir), [], "packed");
}

#[test]
fn a_ref_that_git_is_writing_is_not_read_from_its_lock_file() {
    let (_dir, at) = source();
    let git_dir = at.join(".git");
    std::fs::write(git_dir.join("refs/heads/main.lock"), "").unwrap();
    assert_eq!(missing(&git_dir), []);
}

#[test]
fn objects_that_no_ref_needs_may_be_absent() {
    let (_dir, at) = source();
    let git_dir = at.join(".git");
    std::fs::write(at.join("a"), "dropped").unwrap();
    git(&at, &["commit", "-q", "-am", "dropped"]);
    let blob = git(&at, &["rev-parse", "HEAD:a"]);
    git(&at, &["reset", "-q", "--hard", "HEAD~1"]);
    let path = git_dir.join("objects").join(&blob[..2]).join(&blob[2..]);
    std::fs::remove_file(path).unwrap();
    assert_eq!(missing(&git_dir), []);
}

#[test]
fn an_empty_commit_and_an_unborn_branch_miss_nothing() {
    let dir = tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    let git_dir = dir.path().join(".git");
    assert_eq!(missing(&git_dir), []);
    git(
        dir.path(),
        &["commit", "-q", "--allow-empty", "-m", "empty"],
    );
    let tree = git(dir.path(), &["rev-parse", "HEAD^{tree}"]);
    let path = git_dir.join("objects").join(&tree[..2]).join(&tree[2..]);
    let _ = std::fs::remove_file(path);
    git(dir.path(), &["cat-file", "-e", &tree]);
    assert_eq!(missing(&git_dir), []);
}

#[test]
fn clones_that_leave_objects_out_on_purpose_are_not_damaged() {
    let (dir, at) = source();
    let url = format!("file://{}", at.display());
    let clone = |name: &str, how: &[&str], from: &str| {
        let args = [&["clone", "-q", "--no-checkout"], how, &[from, name]].concat();
        git(dir.path(), &args);
        dir.path().join(name).join(".git")
    };
    let shallow = clone("shallow", &["--depth", "1"], &url);
    assert!(shallow.join("shallow").is_file());
    assert_eq!(missing(&shallow), []);
    let partial = clone("partial", &["--filter=blob:none"], &url);
    assert_eq!(missing_objects(&partial).unwrap(), None);
    let shared = clone("shared", &["--shared"], at.to_str().unwrap());
    assert_eq!(missing_objects(&shared).unwrap(), None);
}
