//! `omo stats` and `omo verify` (ADR-0036), through the commands whose results
//! they measure.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::{tempdir, TempDir};

fn omo(root: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("omo")
        .unwrap()
        .current_dir(root)
        .args(args)
        .assert()
}

fn stdout(done: assert_cmd::assert::Assert) -> String {
    String::from_utf8(done.get_output().stdout.clone()).unwrap()
}

fn stats(root: &Path, more: &[&str]) -> Value {
    let args = [&["stats", "--json"], more].concat();
    serde_json::from_str(&stdout(omo(root, &args).success())).unwrap()
}

fn repo() -> TempDir {
    let dir = tempdir().unwrap();
    omo(dir.path(), &["init"]).success();
    dir
}

/// A workspace `name` with `files`, submitted as `name`.
fn submit(root: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let wc = root.join(format!("wc-{name}"));
    std::fs::create_dir_all(&wc).unwrap();
    for (path, text) in files {
        std::fs::write(wc.join(path), text).unwrap();
    }
    omo(root, &["workspace", "add", name, wc.to_str().unwrap()]).success();
    omo(root, &["stack", "--workspace", name]).success();
    let change = format!("ws/{name}");
    omo(root, &["submit", name, "--title", name, &change]).success();
    wc
}

/// Two agents start from `base` and land `left`, then `right`.
fn race(root: &Path, base: &[(&str, &str)], left: &[(&str, &str)], right: &[(&str, &str)]) {
    submit(root, "base", base);
    omo(root, &["land", "base"]).success();
    submit(root, "left", left);
    submit(root, "right", right);
    omo(root, &["land", "left"]).success();
    omo(root, &["land", "right"]);
}

fn git(dir: &Path, args: &[&str]) {
    let done = Process::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "git {args:?}: {done:?}");
}

/// The path of a git repository with one commit, inside `dir`.
fn git_repo(dir: &Path) -> PathBuf {
    let path = dir.join("git");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "main"]);
    std::fs::write(path.join("a.txt"), "one\n").unwrap();
    git(&path, &["add", "."]);
    git(&path, &["commit", "-q", "-m", "first"]);
    path
}

#[test]
fn each_merge_is_counted_once_in_its_tier() {
    let dir = repo();
    let root = dir.path();
    race(
        root,
        &[
            ("lines.txt", "a\nb\nc\nd\ne\n"),
            ("both.rs", "fn a() {}\n"),
            ("clash.txt", "x\n"),
            ("alone.txt", "x\n"),
        ],
        &[
            ("lines.txt", "A\nb\nc\nd\ne\n"),
            ("both.rs", "fn a() {}\n\nfn left() {}\n"),
            ("clash.txt", "left\n"),
            ("alone.txt", "x\n"),
        ],
        &[
            ("lines.txt", "a\nb\nc\nd\nE\n"),
            ("both.rs", "fn a() {}\n\nfn right() {}\n"),
            ("clash.txt", "right\n"),
            ("alone.txt", "y\n"),
        ],
    );
    let s = stats(root, &[]);
    assert_eq!(s["tier1_commutation"], 1, "{s}");
    assert_eq!(s["tier2_structural"], 1, "{s}");
    assert_eq!(s["tier3_conflict"], 1, "{s}");
    assert_eq!(s["conflicts_resolved"]["good"], 1);
    assert_eq!(s["conflicts_resolved"]["total"], 2);
    assert_eq!(s["conflicts_resolved"]["verdict"], "between");
    assert_eq!(s["files_resolved"], serde_json::json!([2, 3]));
    assert_eq!(s["verdict"], Value::Null, "the trial has only begun");

    let text = stdout(omo(root, &["stats"]).success());
    assert!(
        text.contains("Conflicts resolved automatically: 1 of 2 (50%) [in between]"),
        "{text}"
    );
}

#[test]
fn a_refused_landing_counts_and_trying_again_does_not() {
    let dir = repo();
    let root = dir.path();
    omo(root, &["queue", "add", "strict"]).success();
    for (name, text) in [("base", "x\n"), ("left", "l\n"), ("right", "r\n")] {
        submit(root, name, &[("f.txt", text)]);
        if name == "base" {
            omo(root, &["land", name, "--queue", "strict"]).success();
        }
    }
    omo(root, &["land", "left", "--queue", "strict"]).success();
    for _ in 0..2 {
        omo(root, &["land", "right", "--queue", "strict"]).failure();
        assert_eq!(stats(root, &[])["tier3_conflict"], 1);
    }
}

#[test]
fn files_that_cannot_merge_at_all_are_conflicts() {
    let dir = repo();
    let root = dir.path();
    let wc = submit(root, "base", &[("gone.txt", "x\n"), ("keep.txt", "k\n")]);
    omo(root, &["land", "base"]).success();
    submit(root, "left", &[("gone.txt", "y\n"), ("keep.txt", "k\n")]);
    std::fs::remove_file(wc.join("gone.txt")).unwrap();
    omo(root, &["land", "left"]).success();
    omo(root, &["land", "base"]).failure();
    let s = stats(root, &[]);
    assert_eq!(s["tier3_conflict"], 1, "{s}");
    assert_eq!(s["worse_than_line_merge"], 0, "git stops here too");
}

#[test]
fn duplicate_flags_are_recorded_once_and_judged() {
    let dir = repo();
    let root = dir.path();
    let sum = |name: &str| {
        format!("fn {name}(v: &[i32]) -> i32 {{\n    let mut t = 0;\n    for x in v {{\n        if *x > 0 {{\n            t += x;\n        }}\n    }}\n    println!(\"the total is {{t}}\");\n    t\n}}\n")
    };
    submit(root, "a", &[("a.rs", &sum("alpha"))]);
    submit(root, "b", &[("b.rs", &sum("beta"))]);
    let shown = stdout(omo(root, &["dup", "--threshold", "0.5"]).success());
    omo(root, &["dup", "--threshold", "0.5"]).success();
    let s = stats(root, &[]);
    assert_eq!(s["flags"], 1, "{s}");
    assert_eq!(s["flags_correct"]["verdict"], "no_data");

    let listed = stats(root, &["flags"]);
    let id = listed[0]["id"].as_str().unwrap();
    assert_eq!(listed[0]["left"]["change"], "ws/a");
    assert_eq!(listed[0]["right"]["definition"], "beta");
    assert!(shown.contains(&id[..8]), "{shown}");
    let text = stdout(omo(root, &["stats", "flags"]).success());
    assert!(text.contains("ws/a a.rs:alpha ~ ws/b b.rs:beta"), "{text}");

    omo(root, &["stats", "judge", "zzz", "correct"]).code(2);
    omo(root, &["stats", "judge", &id[..8], "wrong"]).success();
    assert_eq!(stats(root, &[])["flags_correct"]["verdict"], "stop");
    omo(root, &["stats", "judge", &id[..8], "correct"]).success();
    let share = &stats(root, &[])["flags_correct"];
    assert_eq!((&share["good"], &share["total"]), (&1.into(), &1.into()));
    assert_eq!(stats(root, &["flags"]), serde_json::json!([]));
    let all = stats(root, &["flags", "--all"]);
    assert_eq!(all[0]["correct"], true);

    // Scanning named files compares no work in flight.
    omo(
        root,
        &["dup", "--threshold", "0.5", "wc-a/a.rs", "wc-b/b.rs"],
    )
    .success();
    assert_eq!(stats(root, &[])["flags"], 1);
}

#[test]
fn verify_finds_a_damaged_object_and_the_trial_stops() {
    let dir = repo();
    let root = dir.path();
    std::fs::write(root.join("f"), "content").unwrap();
    submit(root, "a", &[("a.txt", "one\n")]);
    omo(root, &["land", "a"]).success();
    let s = stats(root, &[]);
    assert_eq!(s["corruption"], "no_data", "silence proves nothing");
    let text = stdout(omo(root, &["verify"]).success());
    assert!(text.contains("verify: PASS"), "{text}");
    let s = stats(root, &[]);
    assert_eq!(
        (&s["corruption"], &s["checks"]),
        (&"continue".into(), &1.into())
    );

    for entry in std::fs::read_dir(root.join(".omoplata/objects/pack")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "pack") {
            let mut bytes = std::fs::read(&path).unwrap();
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0xff;
            let mut access = std::fs::metadata(&path).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            access.set_readonly(false);
            std::fs::set_permissions(&path, access).unwrap();
            std::fs::write(&path, bytes).unwrap();
        }
    }
    let text = stdout(omo(root, &["verify"]).code(1));
    assert!(text.contains("verify: FAIL"), "{text}");
    let s = stats(root, &[]);
    assert_eq!(
        (&s["corruption"], &s["verdict"]),
        (&"stop".into(), &"stop".into())
    );
    let found = s["incidents"].as_array().unwrap().len();
    omo(root, &["verify"]).code(1);
    let s = stats(root, &[]);
    assert_eq!(s["incidents"].as_array().unwrap().len(), found);
}

#[test]
fn verify_checks_the_bridged_commit_against_what_landed() {
    let dir = repo();
    let root = dir.path();
    let git_dir = git_repo(root);
    let git_path = git_dir.to_str().unwrap();
    omo(root, &["git", "import", git_path]).success();
    let wc = root.join("wc-a");
    omo(
        root,
        &[
            "workspace",
            "add",
            "a",
            wc.to_str().unwrap(),
            "--from",
            "trunk",
        ],
    )
    .success();
    std::fs::write(wc.join("b.txt"), "two\n").unwrap();
    omo(root, &["submit", "a", "--title", "a", "ws/a"]).success();
    omo(root, &["land", "a"]).success();
    omo(root, &["git", "bridge", git_path]).success();
    let s = stats(root, &[]);
    assert_eq!(s["checks"], 2, "the import and the bridge: {s}");
    let text = stdout(omo(root, &["verify", "--git", git_path]).success());
    assert!(text.contains("holds what landed"), "{text}");
    assert_eq!(stats(root, &[])["checks"], 5, "store, round trip, bridge");

    // Say the bridge had written a commit without the landed file.
    let state = root.join(".omoplata/git/bridge/trunk.json");
    let mut bridge: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    let first = Process::new("git")
        .current_dir(&git_dir)
        .args(["rev-parse", "main"])
        .output()
        .unwrap();
    bridge["commit"] = String::from_utf8(first.stdout).unwrap().trim().into();
    std::fs::write(&state, bridge.to_string()).unwrap();
    let text = stdout(omo(root, &["verify", "--git", git_path]).code(1));
    assert!(text.contains("b.txt is missing in git"), "{text}");
    let s = stats(root, &[]);
    assert_eq!(s["corruption"], "stop");
    assert_eq!(s["incidents"].as_array().unwrap().len(), 1, "{s}");
}

#[test]
fn verify_counts_an_unreadable_git_object_as_corruption() {
    let dir = repo();
    let root = dir.path();
    let git_dir = git_repo(root);
    let git_path = git_dir.to_str().unwrap();
    omo(root, &["git", "import", git_path]).success();
    let blob = Process::new("git")
        .current_dir(&git_dir)
        .args(["rev-parse", "HEAD:a.txt"])
        .output()
        .unwrap();
    let hex = String::from_utf8(blob.stdout).unwrap();
    let object = git_dir
        .join(".git/objects")
        .join(&hex[..2])
        .join(hex[2..].trim());
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, "not zlib").unwrap();
    let text = stdout(omo(root, &["verify", "--git", git_path]).code(1));
    assert!(text.contains("verify: FAIL"), "{text}");
    assert_eq!(stats(root, &[])["corruption"], "stop");
}

/// The object a revision of the git repository `dir` names.
fn rev_parse(dir: &Path, rev: &str) -> String {
    let done = Process::new("git")
        .current_dir(dir)
        .args(["rev-parse", rev])
        .output()
        .unwrap();
    assert!(done.status.success(), "{rev}: {done:?}");
    String::from_utf8(done.stdout).unwrap().trim().to_owned()
}

/// An omo repository and the git repository its landed trunk was bridged to.
fn bridged() -> (TempDir, PathBuf) {
    let dir = repo();
    let root = dir.path();
    let git_dir = git_repo(root);
    omo(root, &["git", "import", "git"]).success();
    submit(root, "a", &[("b.txt", "two\n")]);
    omo(root, &["land", "a"]).success();
    omo(root, &["git", "bridge", "git"]).success();
    omo(root, &["verify", "--git", "git"]).success();
    (dir, git_dir)
}

#[test]
fn verify_fails_when_the_bridged_commit_is_lost() {
    for rev in ["omo/trunk", "omo/trunk:b.txt", "main"] {
        let (dir, git_dir) = bridged();
        let root = dir.path();
        let hex = rev_parse(&git_dir, rev);
        let object = git_dir.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
        std::fs::remove_file(object).unwrap();
        for _ in 0..2 {
            let text = stdout(omo(root, &["verify", "--git", "git"]).code(1));
            assert!(
                text.contains(&hex) && text.contains("FAIL"),
                "{rev}: {text}"
            );
        }
        let s = stats(root, &[]);
        assert_eq!(s["corruption"], "stop", "{rev}: {s}");
        assert_eq!(s["incidents"].as_array().unwrap().len(), 1, "{rev}: {s}");
    }
}

#[test]
fn verify_passes_on_a_clone_that_never_got_the_bridged_branch() {
    let (dir, _) = bridged();
    let root = dir.path();
    git(
        root,
        &[
            "clone",
            "-q",
            "--no-local",
            "--single-branch",
            "-b",
            "main",
            "git",
            "other",
        ],
    );
    let text = stdout(omo(root, &["verify", "--git", "other"]).success());
    assert!(text.contains("not in this repository"), "{text}");
    assert_eq!(stats(root, &[])["corruption"], "continue");
}

#[test]
fn damaged_state_of_omo_itself_is_corruption() {
    for (file, args) in [
        ("git/bridge/trunk.json", &["verify", "--git", "git"][..]),
        ("git/map", &["git", "import", "git"]),
        ("submissions/a.json", &["land", "a"]),
        ("oplog.jsonl", &["verify"]),
    ] {
        let dir = repo();
        let root = dir.path();
        git_repo(root);
        omo(root, &["git", "import", "git"]).success();
        submit(root, "a", &[("b.txt", "x\n")]);
        omo(root, &["verify", "--git", "git"]).success();
        let path = root.join(".omoplata").join(file);
        assert!(path.is_file(), "{file}");
        std::fs::write(path, "{\"cut").unwrap();
        omo(root, args).failure();
        let s = stats(root, &[]);
        assert_eq!(s["corruption"], "stop", "{file}: {s}");
    }
}

#[test]
fn damage_is_recorded_in_the_repository_the_command_named() {
    for named in [&["status"][..], &["verify", "--repo"]] {
        let (here, there) = (repo(), repo());
        std::fs::write(there.path().join(".omoplata/oplog.jsonl"), "{\"cut").unwrap();
        let path = there.path().to_str().unwrap();
        omo(here.path(), &[named, &[path]].concat()).failure();
        assert_eq!(stats(there.path(), &[])["corruption"], "stop", "{named:?}");
        assert_eq!(
            stats(here.path(), &[])["corruption"],
            "no_data",
            "{named:?}"
        );
    }
}

#[test]
fn a_git_repository_omo_cannot_read_is_an_interop_failure_not_corruption() {
    let dir = repo();
    let root = dir.path();
    let git_dir = git_repo(root);
    // A submodule, which omo refuses.
    let link = format!("160000,{},sub", "1".repeat(40));
    git(&git_dir, &["update-index", "--add", "--cacheinfo", &link]);
    git(&git_dir, &["commit", "-q", "-m", "submodule"]);
    omo(root, &["git", "import", git_dir.to_str().unwrap()]).code(2);
    // A mistake in the command says nothing about omo.
    omo(root, &["git", "import", "nowhere"]).code(2);
    let s = stats(root, &[]);
    let incidents = s["incidents"].as_array().unwrap();
    assert_eq!(incidents.len(), 1, "{s}");
    assert_eq!(incidents[0]["corruption"], false);
    assert_eq!(s["corruption"], "no_data");
}

#[test]
fn incidents_are_reported_and_dismissed_by_hand() {
    let dir = repo();
    let root = dir.path();
    omo(root, &["stats", "incident", "an edit went missing"]).success();
    let s = stats(root, &[]);
    assert_eq!(s["verdict"], "stop");
    let id = s["incidents"][0]["id"].as_str().unwrap();
    omo(root, &["stats", "dismiss", id, "--reason", " "]).code(2);
    omo(
        root,
        &["stats", "dismiss", id, "--reason", "it was my editor"],
    )
    .success();
    let s = stats(root, &[]);
    assert_eq!(s["corruption"], "no_data");
    let text = stdout(omo(root, &["stats"]).success());
    assert!(text.contains("because: it was my editor"), "{text}");
}

#[test]
fn journals_of_several_clones_add_up_without_counting_twice() {
    let (one, two) = (repo(), repo());
    for root in [one.path(), two.path()] {
        race(
            root,
            &[("f.txt", "x\n")],
            &[("f.txt", "l\n")],
            &[("f.txt", "r\n")],
        );
    }
    omo(two.path(), &["stats", "incident", "only here"]).success();
    let copy = one.path().join("two.jsonl");
    std::fs::copy(two.path().join(".omoplata/stats.jsonl"), &copy).unwrap();
    for also in [two.path(), &copy] {
        let s = stats(one.path(), &["--also", also.to_str().unwrap()]);
        assert_eq!(s["tier3_conflict"], 1, "the same merge in both: {s}");
        assert_eq!(s["incidents"].as_array().unwrap().len(), 1);
    }
    omo(one.path(), &["stats", "--also", "nowhere.jsonl"]).code(2);
    let s = stats(one.path(), &["--since", "2999-01-01"]);
    assert_eq!(s["files_resolved"], serde_json::json!([0, 0]));
}

#[test]
fn an_empty_journal_reports_no_data_and_gc_leaves_it_alone() {
    let dir = repo();
    let root = dir.path();
    let text = stdout(omo(root, &["stats"]).success());
    assert!(text.contains("Nothing recorded yet"), "{text}");
    omo(root, &["stats", "incident", "x"]).success();
    let journal = root.join(".omoplata/stats.jsonl");
    let before = std::fs::read(&journal).unwrap();
    omo(root, &["gc", "--grace", "0"]).success();
    assert_eq!(std::fs::read(&journal).unwrap(), before);
}
