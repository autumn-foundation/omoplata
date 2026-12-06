//! Integration tests for `receive-pack` push over the local transport
//! (ADR-0005), guarded on `git` being on PATH. Each test pushes from a real git
//! repository into a `git init --bare` remote and checks the remote with git's
//! own tools (`fsck`, `log`, `rev-parse`).

use std::path::{Path, PathBuf};
use std::process::Command;

use omoplata_git::{
    fetch_local, push_local, read_refs, GitObjectSource, GitOid, RefStatus, RefUpdate, Rejection,
};
use omoplata_store::Repository;

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.email=test@omoplata.dev",
            "-c",
            "user.name=Omoplata Test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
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
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn commit_file(root: &Path, name: &str, text: &str, message: &str) -> GitOid {
    let path = root.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, text).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", message]);
    GitOid::from_hex(&git(root, &["rev-parse", "HEAD"])).unwrap()
}

/// A worktree repo with two commits (a nested subtree, an executable file).
fn source_repo() -> (tempfile::TempDir, PathBuf) {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().join("src");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    commit_file(&root, "a.txt", "first\n", "first");
    std::fs::write(root.join("run.sh"), "#!/bin/sh\n").unwrap();
    git(&root, &["config", "core.fileMode", "false"]);
    git(&root, &["update-index", "--add", "--chmod=+x", "run.sh"]);
    commit_file(&root, "sub/b.txt", "nested\n", "second");
    (work, root)
}

fn bare_remote(parent: &Path, name: &str) -> PathBuf {
    let remote = parent.join(name);
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare", "-b", "main"]);
    remote
}

fn update(dst: &str, new: Option<GitOid>, force: bool) -> RefUpdate {
    RefUpdate {
        dst: dst.to_owned(),
        new,
        force,
    }
}

fn push(remote: &Path, src_git_dir: &Path, updates: &[RefUpdate]) -> omoplata_git::WirePush {
    let mut src = GitObjectSource::new(src_git_dir);
    push_local(remote.to_str().unwrap(), &mut src, updates).expect("push runs")
}

fn fsck(remote: &Path) {
    git(remote, &["fsck", "--full", "--strict", "--no-dangling"]);
}

#[test]
fn push_into_empty_bare_repo_passes_fsck_and_log() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let remote = bare_remote(work.path(), "remote.git");
    let tip = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD"])).unwrap();

    let result = push(
        &remote,
        &root.join(".git"),
        &[update("refs/heads/main", Some(tip), false)],
    );
    assert_eq!(result.refs[0].status, RefStatus::Updated);
    assert_eq!(result.refs[0].old, None);
    assert!(!result.any_rejected());
    // 2 commits + 3 trees (root twice, sub) + 3 blobs = every object.
    let all = git(&root, &["rev-list", "--objects", "--all"])
        .lines()
        .count();
    assert_eq!(result.objects, all, "an empty remote needs every object");
    assert!(result.pack_bytes > 32);

    fsck(&remote);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), tip.hex());
    assert_eq!(
        git(&remote, &["log", "--format=%s", "main"]),
        "second\nfirst"
    );
    // The executable bit survived: tree entries were sent byte for byte.
    assert!(git(&remote, &["ls-tree", "main", "run.sh"]).starts_with("100755"));
}

#[test]
fn push_through_index_pack_path_also_verifies() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let remote = bare_remote(work.path(), "remote.git");
    // unpackLimit=1 makes receive-pack keep the pack via `index-pack`
    // (strict pack checks) instead of exploding it into loose objects.
    git(&remote, &["config", "receive.unpackLimit", "1"]);
    git(&remote, &["config", "receive.fsckObjects", "true"]);
    let tip = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD"])).unwrap();
    let result = push(
        &remote,
        &root.join(".git"),
        &[update("refs/heads/main", Some(tip), false)],
    );
    assert_eq!(result.refs[0].status, RefStatus::Updated);
    let packs = std::fs::read_dir(remote.join("objects/pack"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .is_ok_and(|e| e.path().extension().is_some_and(|x| x == "pack"))
        })
        .count();
    assert_eq!(packs, 1, "the pushed pack was kept as a pack");
    fsck(&remote);
}

#[test]
fn incremental_push_sends_only_new_objects() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let remote = bare_remote(work.path(), "remote.git");
    let git_dir = root.join(".git");
    let first = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD"])).unwrap();
    push(
        &remote,
        &git_dir,
        &[update("refs/heads/main", Some(first), false)],
    );

    let second = commit_file(&root, "a.txt", "first\nmore\n", "third");
    let result = push(
        &remote,
        &git_dir,
        &[update("refs/heads/main", Some(second), false)],
    );
    assert_eq!(result.refs[0].status, RefStatus::Updated);
    assert_eq!(result.refs[0].old, Some(first));
    // One commit, one root tree, one blob. `sub/` is unchanged and not resent.
    assert_eq!(result.objects, 3);
    fsck(&remote);
    assert_eq!(git(&remote, &["rev-parse", "main"]), second.hex());

    // Pushing again changes nothing and sends nothing.
    let again = push(
        &remote,
        &git_dir,
        &[update("refs/heads/main", Some(second), false)],
    );
    assert_eq!(again.refs[0].status, RefStatus::UpToDate);
    assert_eq!((again.objects, again.pack_bytes), (0, 0));
}

#[test]
fn non_fast_forward_is_refused_unless_forced() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let remote = bare_remote(work.path(), "remote.git");
    let git_dir = root.join(".git");
    let base = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD"])).unwrap();
    let ours = commit_file(&root, "ours.txt", "ours\n", "ours");
    push(
        &remote,
        &git_dir,
        &[update("refs/heads/main", Some(ours), false)],
    );

    // Rewind and commit something else: `ours` is not an ancestor of `theirs`.
    git(&root, &["reset", "-q", "--hard", &base.hex()]);
    let theirs = commit_file(&root, "theirs.txt", "theirs\n", "theirs");

    let refused = push(
        &remote,
        &git_dir,
        &[update("refs/heads/main", Some(theirs), false)],
    );
    assert_eq!(
        refused.refs[0].status,
        RefStatus::Rejected(Rejection::NonFastForward)
    );
    assert!(refused.any_rejected());
    assert_eq!(refused.objects, 0, "nothing is sent for a refused update");
    assert_eq!(git(&remote, &["rev-parse", "main"]), ours.hex());

    let forced = push(
        &remote,
        &git_dir,
        &[update("refs/heads/main", Some(theirs), true)],
    );
    assert_eq!(forced.refs[0].status, RefStatus::Updated);
    assert_eq!(git(&remote, &["rev-parse", "main"]), theirs.hex());
    fsck(&remote);
}

#[test]
fn remote_side_refusal_is_reported_per_ref() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let remote = bare_remote(work.path(), "remote.git");
    let git_dir = root.join(".git");
    let base = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD"])).unwrap();
    let ours = commit_file(&root, "x.txt", "x\n", "x");
    push(
        &remote,
        &git_dir,
        &[update("refs/heads/main", Some(ours), false)],
    );
    git(&remote, &["config", "receive.denyNonFastForwards", "true"]);
    // A forced update passes our check but the remote's own policy refuses it;
    // the other ref in the same push still lands.
    let result = push(
        &remote,
        &git_dir,
        &[
            update("refs/heads/main", Some(base), true),
            update("refs/heads/other", Some(base), false),
        ],
    );
    assert!(matches!(
        &result.refs[0].status,
        RefStatus::Rejected(Rejection::Remote(_))
    ));
    assert_eq!(result.refs[1].status, RefStatus::Updated);
    assert_eq!(git(&remote, &["rev-parse", "main"]), ours.hex());
    assert_eq!(git(&remote, &["rev-parse", "other"]), base.hex());
    fsck(&remote);
}

#[test]
fn tags_and_deletes() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let remote = bare_remote(work.path(), "remote.git");
    let git_dir = root.join(".git");
    git(&root, &["tag", "-a", "v1", "-m", "release one"]);
    let tag = GitOid::from_hex(&git(&root, &["rev-parse", "refs/tags/v1"])).unwrap();
    let tip = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD"])).unwrap();

    // Pushing only the annotated tag sends the tag object and its history.
    let result = push(
        &remote,
        &git_dir,
        &[update("refs/tags/v1", Some(tag), false)],
    );
    assert_eq!(result.refs[0].status, RefStatus::Updated);
    fsck(&remote);
    assert_eq!(git(&remote, &["rev-parse", "v1^{commit}"]), tip.hex());

    // An existing tag is not moved without force, even forward.
    let next = commit_file(&root, "n.txt", "n\n", "next");
    let moved = push(
        &remote,
        &git_dir,
        &[update("refs/tags/v1", Some(next), false)],
    );
    assert_eq!(
        moved.refs[0].status,
        RefStatus::Rejected(Rejection::TagExists)
    );

    // Delete it; deleting it again is refused (no such ref).
    let deleted = push(&remote, &git_dir, &[update("refs/tags/v1", None, false)]);
    assert_eq!(deleted.refs[0].status, RefStatus::Updated);
    assert_eq!(deleted.pack_bytes, 0, "a delete-only push sends no pack");
    assert!(read_refs(&remote)
        .unwrap()
        .iter()
        .all(|(n, _)| n != "refs/tags/v1"));
    let again = push(&remote, &git_dir, &[update("refs/tags/v1", None, false)]);
    assert_eq!(
        again.refs[0].status,
        RefStatus::Rejected(Rejection::NoSuchRef)
    );
    fsck(&remote);
}

#[test]
fn fetch_push_fetch_round_trip_is_equal() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    git(&root, &["tag", "-a", "v1", "-m", "release one"]);
    git(&root, &["checkout", "-q", "-b", "feature"]);
    commit_file(&root, "f.txt", "feature\n", "feature work");
    git(&root, &["checkout", "-q", "main"]);
    let remote = bare_remote(work.path(), "remote.git");

    // Push every branch and tag of the source.
    let local = read_refs(&root.join(".git")).unwrap();
    let updates: Vec<RefUpdate> = local
        .iter()
        .filter(|(n, _)| n.starts_with("refs/"))
        .map(|(n, o)| update(n, Some(*o), false))
        .collect();
    assert_eq!(updates.len(), 3);
    let result = push(&remote, &root.join(".git"), &updates);
    assert!(!result.any_rejected());
    fsck(&remote);

    // Fetch both over the wire: same refs (minus HEAD), same objects, byte for byte.
    let a = fetch_local(
        root.to_str().unwrap(),
        &Repository::init(work.path().join("a")).unwrap(),
    )
    .unwrap();
    let b = fetch_local(
        remote.to_str().unwrap(),
        &Repository::init(work.path().join("b")).unwrap(),
    )
    .unwrap();
    let branches = |r: &[(String, GitOid)]| -> Vec<(String, GitOid)> {
        r.iter()
            .filter(|(n, _)| n.starts_with("refs/"))
            .cloned()
            .collect()
    };
    assert_eq!(branches(&a.refs), branches(&b.refs));
    assert_eq!(a.import.git_objects, b.import.git_objects);
    assert_eq!(a.import.oid_map, b.import.oid_map);
}

#[test]
fn missing_source_object_is_an_error_not_a_broken_remote() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let remote = bare_remote(work.path(), "remote.git");
    let bogus = GitOid::from_bytes([0xab; 20]);
    let mut src = GitObjectSource::new(&root.join(".git"));
    let err = push_local(
        remote.to_str().unwrap(),
        &mut src,
        &[update("refs/heads/main", Some(bogus), false)],
    )
    .unwrap_err();
    assert!(
        matches!(err, omoplata_git::GitError::MissingObject(_)),
        "{err}"
    );
    assert!(read_refs(&remote).unwrap().is_empty(), "no ref moved");
    // The failed push reaped its receive-pack: this thread has no child left
    // behind (a zombie would still be listed until waited on).
    #[cfg(target_os = "linux")]
    {
        let children = std::fs::read_to_string("/proc/thread-self/children").unwrap_or_default();
        assert!(
            children.trim().is_empty(),
            "leftover child processes: {children}"
        );
    }
}

#[test]
fn push_to_a_shallow_remote_sends_what_is_behind_its_boundary() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let first = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD~1"])).unwrap();
    let url = format!("file://{}", root.display());
    let remote = work.path().join("shallow.git");
    git(
        work.path(),
        &[
            "clone",
            "-q",
            "--bare",
            "--depth",
            "1",
            &url,
            remote.to_str().unwrap(),
        ],
    );
    assert!(remote.join("shallow").is_file());

    // `first` is behind the remote's shallow boundary: the remote lacks it
    // even though the local walk from its tip reaches it.
    let result = push(
        &remote,
        &root.join(".git"),
        &[update("refs/heads/old", Some(first), false)],
    );
    assert_eq!(result.refs[0].status, RefStatus::Updated, "{result:?}");
    assert!(
        result.objects >= 1,
        "the commit behind the boundary is sent"
    );
    assert_eq!(git(&remote, &["rev-parse", "old"]), first.hex());
    assert_eq!(git(&remote, &["log", "--format=%s", "old"]), "first");
}

#[test]
fn two_updates_of_one_ref_are_refused_before_anything_is_sent() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping");
        return;
    }
    let (work, root) = source_repo();
    let remote = bare_remote(work.path(), "remote.git");
    let head = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD"])).unwrap();
    let first = GitOid::from_hex(&git(&root, &["rev-parse", "HEAD~1"])).unwrap();
    let mut src = GitObjectSource::new(&root.join(".git"));
    let err = push_local(
        remote.to_str().unwrap(),
        &mut src,
        &[
            update("refs/tags/release", Some(first), false),
            update("refs/tags/release", Some(head), false),
        ],
    )
    .unwrap_err();
    assert!(
        matches!(&err, omoplata_git::GitError::BadRef { name, .. } if name == "refs/tags/release"),
        "{err}"
    );
    assert!(read_refs(&remote).unwrap().is_empty(), "no ref moved");
}
