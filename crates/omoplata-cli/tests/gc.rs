//! `omo op expire` and `omo gc` (ADR-0029).
//!
//! Expiring the op log must not change what lands: a change authored before
//! the horizon still merges against the trunk it was authored on. And gc must
//! keep everything the repository still names while removing old snapshots.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::Path;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

const A1: &str = "fn a() -> u32 {\n    1\n}\n";
const A2: &str = "fn a() -> u32 {\n    10\n}\n";
const B1: &str = "fn b() -> u32 {\n    2\n}\n";
const B2: &str = "fn b() -> u32 {\n    20\n}\n";

fn file(a: &str, b: &str) -> String {
    format!("{a}\n{b}")
}

fn add_workspace(root: &Path, name: &str, from: Option<&str>) {
    let wc = root.join(format!("wc-{name}"));
    let mut cmd = omo();
    cmd.args(["workspace", "add", name, wc.to_str().unwrap(), "--repo"])
        .arg(root);
    if let Some(from) = from {
        cmd.args(["--from", from]);
    }
    cmd.assert().success();
}

/// Write `lib.rs` in workspace `name` and snapshot it.
fn edit(root: &Path, name: &str, content: &str) {
    std::fs::write(root.join(format!("wc-{name}")).join("lib.rs"), content).unwrap();
    omo()
        .args(["stack", "--workspace", name, "--repo"])
        .arg(root)
        .assert()
        .success();
}

fn submit(root: &Path, name: &str, sub: &str) {
    omo()
        .args([
            "submit",
            sub,
            "--title",
            sub,
            &format!("ws/{name}"),
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
}

fn land(root: &Path, sub: &str) -> serde_json::Value {
    let out = omo()
        .args(["land", sub, "--queue", "trunk", "--json", "--repo"])
        .arg(root)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

fn stdout(root: &Path, args: &[&str]) -> String {
    let out = omo()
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

fn refs(root: &Path) -> Vec<(String, String)> {
    stdout(root, &["ref", "list"])
        .lines()
        .filter_map(|l| {
            let (name, id) = l.split_once(' ')?;
            Some((name.to_owned(), id.trim().to_owned()))
        })
        .collect()
}

/// The content of `lib.rs` in the tree `tree`.
fn lib_rs(root: &Path, tree: &str) -> String {
    let listing = stdout(root, &["cat", tree]);
    let blob = listing
        .lines()
        .find(|l| l.ends_with(" lib.rs"))
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap()
        .to_owned();
    stdout(root, &["cat", &blob])
}

fn head(root: &Path) -> String {
    let tree = refs(root)
        .into_iter()
        .find(|(n, _)| n == "reconciled/trunk")
        .map(|(_, id)| id)
        .unwrap();
    lib_rs(root, &tree)
}

fn carried(report: &serde_json::Value) -> u64 {
    report["carried"]
        .as_u64()
        .or_else(|| report["reconciled"]["carried"].as_u64())
        .unwrap_or_else(|| panic!("no carried count in {report}"))
}

/// Every ref's tree, and every entry in it, can still be read.
fn assert_refs_readable(root: &Path) {
    for (name, id) in refs(root) {
        let listing = stdout(root, &["cat", &id]);
        for line in listing.lines() {
            if let Some(child) = line.split_whitespace().nth(1) {
                omo()
                    .args(["cat", child, "--repo"])
                    .arg(root)
                    .assert()
                    .success();
            }
        }
        assert!(!listing.is_empty(), "{name} reads back");
    }
}

#[test]
fn a_change_authored_before_the_horizon_still_lands_against_its_base() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    add_workspace(root, "w0", None);
    edit(root, "w0", &file(A1, B1));
    submit(root, "w0", "s0");
    land(root, "s0");

    // w1 is authored against trunk = (A1, B1) and waits.
    add_workspace(root, "w1", Some("trunk"));
    edit(root, "w1", &file(A2, B1));
    submit(root, "w1", "s1");

    // Meanwhile w2 changes b() and lands, with a few snapshots on the way.
    add_workspace(root, "w2", Some("trunk"));
    edit(root, "w2", &file(A1, "fn b() -> u32 {\n    3\n}\n"));
    edit(root, "w2", &file(A1, B2));
    submit(root, "w2", "s2");
    land(root, "s2");
    assert_eq!(head(root), file(A1, B2));

    // Fold the whole history away, then collect.
    omo()
        .args(["op", "expire", "--keep", "0", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("kept the authoring base of"));
    omo()
        .args(["gc", "--grace", "0", "--repo"])
        .arg(root)
        .assert()
        .success();
    assert_refs_readable(root);

    // s1 still merges three-way against (A1, B1): its a() edit lands and
    // w2's b() edit survives. Against the current head as base it would
    // have reverted b() to B1.
    let report = land(root, "s1");
    assert_eq!(carried(&report), 0);
    assert_eq!(head(root), file(A2, B2));
    assert_refs_readable(root);
}

#[test]
fn gc_removes_expired_snapshots_and_keeps_what_refs_name() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    add_workspace(root, "w1", None);
    for i in 0..5 {
        edit(root, "w1", &format!("fn v() -> u32 {{\n    {i}\n}}\n"));
    }
    submit(root, "w1", "s1");
    land(root, "s1");

    // Without expiry the op log names every snapshot, so gc keeps them all
    // (it may still drop scratch blobs a merge wrote and nothing names).
    omo()
        .args(["gc", "--grace", "0", "--repo"])
        .arg(root)
        .assert()
        .success();
    let log = stdout(root, &["op", "log"]);
    let mut snapshots = 0;
    for id in log.split_whitespace().filter(|w| w.starts_with("sha256:")) {
        omo()
            .args(["cat", id, "--repo"])
            .arg(root)
            .assert()
            .success();
        snapshots += 1;
    }
    assert!(snapshots >= 5, "{log}");

    omo()
        .args(["op", "expire", "--keep", "1", "--repo"])
        .arg(root)
        .assert()
        .success();
    let log = stdout(root, &["op", "log"]);
    assert!(log.contains("checkpoint:"), "{log}");

    // A dry run reports and changes nothing.
    let dry = stdout(root, &["gc", "--grace", "0", "--dry-run"]);
    assert!(dry.contains("would remove"), "{dry}");
    assert!(!dry.contains("would remove 0 "), "{dry}");
    let again = stdout(root, &["gc", "--grace", "0", "--dry-run"]);
    assert_eq!(dry, again);

    // A long grace period keeps the young garbage.
    let kept = stdout(root, &["gc"]);
    assert!(kept.contains("removed 0 "), "{kept}");

    let real = stdout(root, &["gc", "--grace", "0"]);
    assert!(
        real.contains("removed") && !real.contains("removed 0 "),
        "{real}"
    );
    assert_refs_readable(root);
    assert_eq!(
        lib_rs(
            root,
            &refs(root)
                .into_iter()
                .find(|(n, _)| n == "ws/w1")
                .map(|(_, id)| id)
                .unwrap()
        ),
        "fn v() -> u32 {\n    4\n}\n"
    );
    let after = stdout(root, &["gc", "--grace", "0"]);
    assert!(after.contains("removed 0 "), "{after}");

    // The workspace keeps working after the collection.
    edit(root, "w1", "fn v() -> u32 {\n    5\n}\n");
    submit(root, "w1", "s2");
    land(root, "s2");
    assert_refs_readable(root);
}

#[test]
fn expire_needs_a_horizon_and_gc_a_valid_grace() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    omo()
        .args(["op", "expire", "--repo"])
        .arg(root)
        .assert()
        .failure();
    omo()
        .args(["gc", "--grace", "5y", "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("unit"));
    omo()
        .args(["op", "expire", "--before", "10", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing to expire"));
    omo()
        .args(["gc", "--grace", "30m", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("younger than 30m"));
}
