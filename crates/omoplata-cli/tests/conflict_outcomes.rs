//! Scriptable conflict outcomes (#35): distinct exit codes, `--json` reports,
//! `--repo` on `omo conflicts`, and explicit empty markers.
//!
//! Exit-code contract (see `src/exit.rs`): 0 ok, 1 fresh conflict, 2 usage or
//! runtime error, 3 conflict values carried.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::Path;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

const BASE: &str = "pub fn greeting() -> &'static str { \"hello\" }\npub fn other() -> u32 { 1 }\n";
const W1: &str =
    "pub fn greeting() -> &'static str { \"hello from w1\" }\npub fn other() -> u32 { 1 }\n";
const W2: &str =
    "pub fn greeting() -> &'static str { \"hello from w2\" }\npub fn other() -> u32 { 1 }\n";

/// Register workspace `name` with `lib.rs = content`, snapshot and submit it
/// as `sub` (auto-approved).
fn submit(root: &Path, name: &str, content: &str, sub: &str) {
    let wc = root.join(format!("wc-{name}"));
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("lib.rs"), content).unwrap();
    omo()
        .args(["workspace", "add", name, wc.to_str().unwrap(), "--repo"])
        .arg(root)
        .assert()
        .success();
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

fn land(root: &Path, sub: &str) {
    omo()
        .args(["land", sub, "--repo"])
        .arg(root)
        .assert()
        .success();
}

/// The pilot's scenario: base lands, w1 and w2 both edit `greeting`, w1 lands
/// clean; returns with w2 submitted but not landed.
fn pilot(root: &Path) {
    omo().arg("init").arg(root).assert().success();
    submit(root, "base", BASE, "s0");
    land(root, "s0");
    submit(root, "w1", W1, "s1");
    submit(root, "w2", W2, "s2");
    land(root, "s1");
}

fn json_of(out: &[u8]) -> serde_json::Value {
    serde_json::from_slice(out).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON value ({e}): {}",
            String::from_utf8_lossy(out)
        )
    })
}

#[test]
fn land_json_reports_carried_count_as_data_and_exits_zero() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    pilot(root);
    let out = omo()
        .args(["land", "s2", "--json", "--repo"])
        .arg(root)
        .assert()
        .code(0)
        .get_output()
        .stdout
        .clone();
    let v = json_of(&out);
    assert_eq!(v["queue"], "trunk");
    assert_eq!(v["landed"][0]["submission"], "s2");
    assert_eq!(v["reconciled"]["ref"], "reconciled/trunk");
    assert_eq!(v["reconciled"]["carried"], 1);
    assert_eq!(v["reconciled"]["conflicted_files"][0], "lib.rs");
    assert_eq!(v["validation"], serde_json::Value::Null);
}

#[test]
fn land_json_clean_landing_carries_zero() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    submit(root, "base", BASE, "s0");
    let out = omo()
        .args(["land", "s0", "--json", "--repo"])
        .arg(root)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(json_of(&out)["reconciled"]["carried"], 0);
}

#[test]
fn land_text_points_at_conflicts_and_resolve_when_carrying() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    pilot(root);
    omo()
        .args(["land", "s2", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stderr(predicate::str::contains("1 carrying 1 conflict value(s)"))
        .stderr(predicate::str::contains("omo conflicts --queue trunk"));
}

#[test]
fn reconcile_json_and_exit_three_when_carrying() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    submit(root, "base", BASE, "s0");
    land(root, "s0");
    submit(root, "w1", W1, "s1");
    submit(root, "w2", W2, "s2");
    let out = omo()
        .args(["reconcile", "s1", "s2", "--json", "--repo"])
        .arg(root)
        .assert()
        .code(3)
        .get_output()
        .stdout
        .clone();
    let v = json_of(&out);
    assert_eq!(v["submissions"], serde_json::json!(["s1", "s2"]));
    assert_eq!(v["reconciled"]["carried"], 1);
}

#[test]
fn conflicts_file_mode_exits_three_with_values_and_zero_without() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(
        &file,
        "<<<<<<< left\nfn a() {}\n=======\nfn a() { () }\n>>>>>>> right\n",
    )
    .unwrap();
    omo()
        .arg("conflicts")
        .arg(&file)
        .assert()
        .code(3)
        .stdout(predicate::str::contains("a  line 1"));

    let out = omo()
        .arg("conflicts")
        .arg(&file)
        .arg("--json")
        .assert()
        .code(3)
        .get_output()
        .stdout
        .clone();
    let v = json_of(&out);
    assert_eq!(v["count"], 1);
    assert_eq!(v["values"][0]["definition"], "a");
    assert_eq!(v["values"][0]["line"], 1);
    assert_eq!(v["values"][0]["end_line"], 5);
    assert_eq!(v["values"][0]["queue"], serde_json::Value::Null);

    std::fs::write(&file, "fn a() {}\n").unwrap();
    omo()
        .arg("conflicts")
        .arg(&file)
        .assert()
        .code(0)
        .stdout(predicate::str::contains("no conflict values"));
}

#[test]
fn conflicts_usage_error_and_malformed_markers_exit_two_not_three() {
    // A usage error is 2 (clap), distinct from "values present" (3).
    omo().args(["conflicts", "--bogus"]).assert().code(2);

    let dir = tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(&file, "<<<<<<< left\nfn a() {}\n").unwrap();
    omo()
        .arg("conflicts")
        .arg(&file)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("malformed conflict markers"));
}

#[test]
fn conflicts_accepts_repo_and_scans_landed_heads() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    pilot(root);
    // Clean before w2 lands.
    omo()
        .args(["conflicts", "--repo"])
        .arg(root)
        .assert()
        .code(0)
        .stdout(predicate::str::contains("no conflict values"));
    land(root, "s2");
    omo()
        .args(["conflicts", "--repo"])
        .arg(root)
        .assert()
        .code(3)
        .stdout(predicate::str::contains(
            "[trunk] lib.rs greeting lines 1-5",
        ));
    // A tree-relative path filters; a path with no values is clean.
    omo()
        .args(["conflicts", "lib.rs", "--repo"])
        .arg(root)
        .assert()
        .code(3);
    omo()
        .args(["conflicts", "nope.rs", "--repo"])
        .arg(root)
        .assert()
        .code(0);
    // An unknown queue is an error, not "clean".
    omo()
        .args(["conflicts", "--queue", "no-such-queue", "--repo"])
        .arg(root)
        .assert()
        .code(2);
}

#[test]
fn merge_file_carried_values_exit_three() {
    let dir = tempdir().unwrap();
    let carried = "<<<<<<< left\nfn a() {}\n=======\nfn a() { () }\n>>>>>>> right\n";
    let base = dir.path().join("base.rs");
    let left = dir.path().join("left.rs");
    let right = dir.path().join("right.rs");
    std::fs::write(&base, format!("{carried}fn b() {{}}\n")).unwrap();
    std::fs::write(&left, format!("{carried}fn b() {{}}\nfn c() {{}}\n")).unwrap();
    std::fs::write(&right, format!("{carried}fn b() {{ 1; }}\n")).unwrap();
    omo()
        .arg("merge-file")
        .arg(&base)
        .arg(&left)
        .arg(&right)
        .assert()
        .code(3)
        .stderr(predicate::str::contains("carried forward"));
}

#[test]
fn empty_ref_list_and_op_log_print_an_explicit_marker() {
    let dir = tempdir().unwrap();
    omo().arg("init").arg(dir.path()).assert().success();
    omo()
        .args(["ref", "list", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("(no refs)"));
    omo()
        .args(["op", "log", "--repo"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("(no operations)"));
}

/// Regression: folding a change whose base equals the head (only one side
/// changed) must keep its content byte-identical; the structural driver used
/// to drop the trailing newline of a freshly added file.
#[test]
fn landing_onto_an_unchanged_head_keeps_content_byte_identical() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    submit(root, "base", BASE, "s0");
    land(root, "s0");
    let wc = root.join("wc-check");
    omo()
        .args(["workspace", "add", "check", wc.to_str().unwrap(), "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args([
            "switch",
            "reconciled/trunk",
            "--workspace",
            "check",
            "--force",
            "--repo",
        ])
        .arg(root)
        .assert()
        .success();
    assert_eq!(std::fs::read_to_string(wc.join("lib.rs")).unwrap(), BASE);
}
