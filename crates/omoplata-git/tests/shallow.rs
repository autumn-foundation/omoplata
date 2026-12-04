//! Shallow-clone import and export against real git (issue #30), plus the
//! import durability shape (issue #31). Guarded on `git` being on PATH.

use std::path::{Path, PathBuf};
use std::process::Command;

use omoplata_git::{
    export_matches_source, export_repo, import_repo, read_shallow, verify_repo, GitError,
};
use omoplata_store::Repository;

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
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
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A 4-commit source repo, and a `--depth 2` clone of it. Returns the tempdir
/// holding both and the clone's `.git`.
fn shallow_clone() -> (tempfile::TempDir, PathBuf) {
    let work = tempfile::tempdir().unwrap();
    let src = work.path().join("src");
    std::fs::create_dir(&src).unwrap();
    git_out(&src, &["init", "-q", "-b", "main"]);
    for i in 1..=4 {
        std::fs::write(src.join("file.txt"), format!("version {i}\n")).unwrap();
        std::fs::create_dir_all(src.join("dir")).unwrap();
        std::fs::write(src.join("dir").join(format!("f{i}.txt")), b"x\n").unwrap();
        git_out(&src, &["add", "-A"]);
        git_out(&src, &["commit", "-q", "-m", &format!("commit {i}")]);
    }
    let url = format!("file://{}", src.display());
    git_out(work.path(), &["clone", "-q", "--depth", "2", &url, "clone"]);
    let git_dir = work.path().join("clone").join(".git");
    (work, git_dir)
}

#[test]
fn shallow_clone_imports_with_boundary_as_root() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping shallow test");
        return;
    }
    let (work, git_dir) = shallow_clone();
    assert_eq!(
        read_shallow(&git_dir).unwrap().len(),
        1,
        "fixture is shallow"
    );
    // The gate passes on a shallow repo (it only round-trips present objects).
    verify_repo(&git_dir).unwrap();

    let store = work.path().join("store");
    let repo = Repository::init(&store).unwrap();
    let import = import_repo(&git_dir, &repo).expect("shallow import succeeds");
    assert_eq!(import.commits, 2, "only the two fetched commits");
    assert_eq!(
        import.shallow.len(),
        1,
        "one boundary commit, imported as a root"
    );
    let boundary = *import.shallow.iter().next().unwrap();
    let commit = &import.commit_dag[&boundary];
    assert_eq!(
        commit.parents.len(),
        1,
        "boundary keeps its parent link (I9)"
    );
    assert!(
        !import.commit_dag.contains_key(&commit.parents[0]),
        "the parent beyond the boundary is not invented"
    );
    // commit_log handles the boundary as a root.
    assert_eq!(import.commit_log().len(), 2);
}

#[test]
fn shallow_import_exports_as_the_same_shallow_repo() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping shallow test");
        return;
    }
    let (work, git_dir) = shallow_clone();
    let repo = Repository::init(work.path().join("store")).unwrap();
    let import = import_repo(&git_dir, &repo).unwrap();

    let out = work.path().join("export");
    export_repo(&import, &out).unwrap();
    assert_eq!(read_shallow(&out).unwrap(), read_shallow(&git_dir).unwrap());
    assert!(export_matches_source(&git_dir, &out).unwrap());

    // Git itself accepts the exported directory as a valid shallow repository.
    let out_s = out.to_string_lossy().into_owned();
    let log = git_out(
        work.path(),
        &["--git-dir", &out_s, "log", "--format=%s", "HEAD"],
    );
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        vec!["commit 4", "commit 3"]
    );
    git_out(work.path(), &["--git-dir", &out_s, "fsck", "--no-dangling"]);
}

/// A missing parent that the repository does *not* declare shallow is real
/// damage, and the error says which commit and which parent, instead of an
/// unexplained "object not present".
#[test]
fn missing_parent_without_shallow_file_is_named() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping shallow test");
        return;
    }
    let (work, git_dir) = shallow_clone();
    std::fs::remove_file(git_dir.join("shallow")).unwrap();
    let repo = Repository::init(work.path().join("store")).unwrap();
    match import_repo(&git_dir, &repo) {
        Err(GitError::MissingParent { commit, parent }) => {
            assert_eq!(commit.len(), 40);
            assert_eq!(parent.len(), 40);
        }
        other => panic!("expected MissingParent, got {other:?}"),
    }
}

/// Issue #31: import publishes its objects through one batch, so the store
/// holds only complete objects and no staging leftovers afterwards.
#[test]
fn import_leaves_no_staging_files() {
    if !git_available() {
        eprintln!("note: `git` not on PATH; skipping shallow test");
        return;
    }
    let (work, git_dir) = shallow_clone();
    let repo = Repository::init(work.path().join("store")).unwrap();
    let import = import_repo(&git_dir, &repo).unwrap();
    for id in import.oid_map.values() {
        repo.read_object(id)
            .expect("every mapped object is readable");
    }
    let mut stack = vec![repo.control_dir().join("objects")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            if entry.path().is_dir() {
                stack.push(entry.path());
            } else {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(!name.contains(".tmp."), "staging file left: {name}");
            }
        }
    }
}
