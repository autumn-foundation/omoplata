//! Multi-approval thresholds and named-reviewer queue policies (ADR-0015).

use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

const FOO: &str = "fn foo() -> i32 {\n    1\n}\n";

/// A pending submission `sub` by `author` over a workspace holding `FOO`.
fn pending_submission(root: &Path, sub: &str, author: &str) {
    let wc = root.join("wc-dev");
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("lib.rs"), FOO).unwrap();
    omo()
        .args(["workspace", "add", "dev", wc.to_str().unwrap(), "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["stack", "--workspace", "dev", "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args([
            "submit",
            sub,
            "--title",
            sub,
            "--author",
            author,
            "--pending",
            "ws/dev",
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
}

fn approve(root: &Path, sub: &str, by: &str) -> assert_cmd::assert::Assert {
    omo()
        .args(["approve", sub, "--by", by, "--repo"])
        .arg(root)
        .assert()
        .success()
}

fn land(root: &Path, sub: &str, queue: &str) -> assert_cmd::assert::Assert {
    omo()
        .args(["land", sub, "--queue", queue, "--repo"])
        .arg(root)
        .assert()
}

fn init(root: &Path) {
    omo().arg("init").arg(root).assert().success();
}

#[test]
fn two_approval_queue_refuses_one_and_lands_with_two() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    omo()
        .args(["queue", "add", "release", "--min-approvals", "2", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains("approval=2"));
    pending_submission(r, "sub-1", "agent-1");

    approve(r, "sub-1", "alice").stdout(predicate::str::contains(
        "approved sub-1 (by alice; 1 approval: alice)",
    ));
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains(
            "not approved enough for queue release: it has 1 of 2 required approvals",
        ));

    // The same reviewer again does not count twice.
    approve(r, "sub-1", "alice").stdout(predicate::str::contains("already approved sub-1"));
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains("1 of 2"));

    approve(r, "sub-1", "bob").stdout(predicate::str::contains("2 approvals: alice, bob"));
    land(r, "sub-1", "release").success();
}

#[test]
fn named_reviewer_must_approve() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    omo()
        .args(["queue", "add", "release", "--reviewer", "lead", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains("approval=1 incl:lead"));
    pending_submission(r, "sub-1", "agent-1");
    approve(r, "sub-1", "alice");
    approve(r, "sub-1", "bob");
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains(
            "it still needs approval from lead",
        ));
    approve(r, "sub-1", "lead");
    land(r, "sub-1", "release").success();
}

#[test]
fn excluded_author_cannot_self_approve() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    omo()
        .args(["queue", "add", "release", "--exclude-author", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains("approval=1 not-author"));
    pending_submission(r, "sub-1", "agent-1");
    approve(r, "sub-1", "agent-1");
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains(
            "author's own approval does not count",
        ));
    approve(r, "sub-1", "alice");
    land(r, "sub-1", "release").success();
}

#[test]
fn trunk_keeps_single_approval_default() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    pending_submission(r, "sub-1", "agent-1");
    land(r, "sub-1", "trunk")
        .failure()
        .stderr(predicate::str::contains(
            "submission sub-1 is not approved (queue trunk)",
        ));
    approve(r, "sub-1", "alice");
    land(r, "sub-1", "trunk").success();
}

#[test]
fn policy_flags_are_validated() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    omo()
        .args(["queue", "add", "q0", "--min-approvals", "0", "--repo"])
        .arg(r)
        .assert()
        .failure();
    omo()
        .args([
            "queue",
            "add",
            "q1",
            "--no-approval",
            "--min-approvals",
            "2",
            "--repo",
        ])
        .arg(r)
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
    omo()
        .args(["queue", "add", "q2", "--no-approval", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains("approval=waived"));
}

#[test]
fn queue_list_shows_threshold_and_reviewers() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    omo()
        .args([
            "queue",
            "add",
            "release",
            "--min-approvals",
            "3",
            "--reviewer",
            "lead",
            "--reviewer",
            "sec",
            "--reviewer",
            "lead",
            "--exclude-author",
            "--repo",
        ])
        .arg(r)
        .assert()
        .success();
    omo()
        .args(["queue", "list", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "approval=3 incl:lead,sec not-author",
        ));
}

#[test]
fn push_authority_enforces_its_threshold() {
    let dir_a = tempdir().unwrap();
    let a = dir_a.path();
    init(a);
    omo()
        .args(["queue", "add", "release", "--min-approvals", "2", "--repo"])
        .arg(a)
        .assert()
        .success();
    let dir_b = tempdir().unwrap();
    let b = dir_b.path();
    init(b);
    pending_submission(b, "sub-1", "agent-1");
    approve(b, "sub-1", "alice");
    omo()
        .args(["remote", "add", "origin", a.to_str().unwrap(), "--repo"])
        .arg(b)
        .assert()
        .success();
    let push = || {
        omo()
            .args(["push", "origin", "sub-1", "--queue", "release", "--repo"])
            .arg(b)
            .assert()
    };
    push()
        .failure()
        .stderr(predicate::str::contains("1 of 2 required approvals"));
    approve(b, "sub-1", "bob");
    push().success();
}

#[test]
fn backport_into_stricter_queue_needs_its_threshold() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    omo()
        .args(["queue", "add", "release", "--min-approvals", "2", "--repo"])
        .arg(r)
        .assert()
        .success();
    pending_submission(r, "sub-1", "agent-1");
    approve(r, "sub-1", "alice");
    land(r, "sub-1", "trunk").success();
    let backport = || {
        omo()
            .args(["backport", "sub-1", "--to", "release", "--repo"])
            .arg(r)
            .assert()
    };
    backport()
        .failure()
        .stderr(predicate::str::contains("1 of 2 required approvals"));
    approve(r, "sub-1", "bob");
    backport().success();
}

#[test]
fn concurrent_approvals_are_all_recorded() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    omo()
        .args(["queue", "add", "release", "--min-approvals", "8", "--repo"])
        .arg(r)
        .assert()
        .success();
    pending_submission(r, "sub-1", "agent-1");
    let bin = assert_cmd::cargo::cargo_bin("omo");
    let children: Vec<_> = (0..8)
        .map(|i| {
            std::process::Command::new(&bin)
                .args(["approve", "sub-1", "--by", &format!("rev-{i}"), "--repo"])
                .arg(r)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    land(r, "sub-1", "release").success();
}
