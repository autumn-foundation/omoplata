//! Re-landing a change after editing it (ADR-0023).
//!
//! A change that already landed diffs from its own landed tip, not from the
//! trunk it was first authored against. Before the fix every second landing of
//! a workspace's change reported a conflict between its old and new content,
//! and landing it again unchanged nested conflict markers into trunk.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::Path;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

const A1: &str = "fn a() -> u32 {\n    1\n}\n";
const A2: &str = "fn a() -> u32 {\n    10\n}\n";
const A3: &str = "fn a() -> u32 {\n    30\n}\n";
const B1: &str = "fn b() -> u32 {\n    2\n}\n";
const B2: &str = "fn b() -> u32 {\n    20\n}\n";

fn file(a: &str, b: &str) -> String {
    format!("{a}\n{b}")
}

/// Register workspace `name` at `wc-<name>`, optionally starting from `from`.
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

/// Write `lib.rs` in workspace `name`, snapshot it, and submit it as `sub`.
fn edit_and_submit(root: &Path, name: &str, content: &str, sub: &str) {
    std::fs::write(root.join(format!("wc-{name}")).join("lib.rs"), content).unwrap();
    omo()
        .args(["stack", "--workspace", name, "--repo"])
        .arg(root)
        .assert()
        .success();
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

/// Land `sub` on `queue` and return the `--json` report.
fn land(root: &Path, sub: &str, queue: &str) -> serde_json::Value {
    let out = omo()
        .args(["land", sub, "--queue", queue, "--json", "--repo"])
        .arg(root)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

/// Run `omo` with `args` against `root` and return stdout.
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

/// The content of `lib.rs` in `reconciled/<queue>`.
fn head(root: &Path, queue: &str) -> String {
    let refs = stdout(root, &["ref", "list"]);
    let name = format!("reconciled/{queue} ");
    let tree = refs
        .lines()
        .find_map(|l| l.strip_prefix(&name))
        .unwrap()
        .trim()
        .to_owned();
    let listing = stdout(root, &["cat", &tree]);
    let blob = listing
        .lines()
        .find(|l| l.ends_with(" lib.rs"))
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap()
        .to_owned();
    stdout(root, &["cat", &blob])
}

/// The carried-value count from a `land --json` report.
fn carried(report: &serde_json::Value) -> u64 {
    report["carried"]
        .as_u64()
        .or_else(|| report["reconciled"]["carried"].as_u64())
        .unwrap_or_else(|| panic!("no carried count in {report}"))
}

#[test]
fn relanding_an_edited_change_is_clean() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    add_workspace(root, "w1", None);

    edit_and_submit(root, "w1", &file(A1, B1), "s1");
    assert_eq!(carried(&land(root, "s1", "trunk")), 0);

    // The bug: same change, edited, re-submitted under the same id.
    edit_and_submit(root, "w1", &file(A2, B1), "s1");
    assert_eq!(carried(&land(root, "s1", "trunk")), 0);
    assert_eq!(head(root, "trunk"), file(A2, B1));

    // And under a fresh submission id.
    edit_and_submit(root, "w1", &file(A3, B1), "s2");
    assert_eq!(carried(&land(root, "s2", "trunk")), 0);
    assert_eq!(head(root, "trunk"), file(A3, B1));

    omo()
        .args(["conflicts", "--queue", "trunk", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("no conflict values"));
}

#[test]
fn relanding_unchanged_content_is_a_no_op() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    add_workspace(root, "w1", None);

    edit_and_submit(root, "w1", &file(A1, B1), "s1");
    land(root, "s1", "trunk");
    edit_and_submit(root, "w1", &file(A2, B1), "s2");
    land(root, "s2", "trunk");
    // Before the fix each of these nested another layer of conflict markers.
    for sub in ["s3", "s4"] {
        edit_and_submit(root, "w1", &file(A2, B1), sub);
        assert_eq!(carried(&land(root, sub, "trunk")), 0);
        assert_eq!(head(root, "trunk"), file(A2, B1));
    }
}

#[test]
fn relanding_keeps_work_landed_since() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    add_workspace(root, "w1", None);
    edit_and_submit(root, "w1", &file(A1, B1), "s1");
    land(root, "s1", "trunk");

    // w2 starts from trunk and edits `b`; w1 never pulls it.
    add_workspace(root, "w2", Some("trunk"));
    edit_and_submit(root, "w2", &file(A1, B2), "s2");
    assert_eq!(carried(&land(root, "s2", "trunk")), 0);

    // w1 edits `a` on top of its own old content and re-lands: both survive,
    // and w1's stale `b` is not read as reverting w2's edit.
    edit_and_submit(root, "w1", &file(A2, B1), "s3");
    assert_eq!(carried(&land(root, "s3", "trunk")), 0);
    assert_eq!(head(root, "trunk"), file(A2, B2));
}

#[test]
fn relanding_over_a_real_conflict_still_carries_it() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    add_workspace(root, "w1", None);
    edit_and_submit(root, "w1", &file(A1, B1), "s1");
    land(root, "s1", "trunk");

    // w2 changes `a` one way, w1 the other way: a true conflict.
    add_workspace(root, "w2", Some("trunk"));
    edit_and_submit(root, "w2", &file(A3, B1), "s2");
    land(root, "s2", "trunk");
    edit_and_submit(root, "w1", &file(A2, B1), "s3");
    assert_eq!(carried(&land(root, "s3", "trunk")), 1);
    let merged = head(root, "trunk");
    assert!(
        merged.contains("    30") && merged.contains("    10"),
        "{merged}"
    );
    assert_eq!(merged.matches("<<<<<<<").count(), 1, "{merged}");
}

#[test]
fn relanding_on_a_strict_queue_is_admitted() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    omo()
        .args(["queue", "add", "rel", "--no-approval", "--repo"])
        .arg(root)
        .assert()
        .success();
    add_workspace(root, "w1", None);
    edit_and_submit(root, "w1", &file(A1, B1), "s1");
    land(root, "s1", "rel");
    // A strict queue refused this re-land outright before the fix.
    edit_and_submit(root, "w1", &file(A2, B1), "s1");
    assert_eq!(carried(&land(root, "s1", "rel")), 0);
    assert_eq!(head(root, "rel"), file(A2, B1));
}
