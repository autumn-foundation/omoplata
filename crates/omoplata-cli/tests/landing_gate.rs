//! The kernel admission gate on the landing path (I8/I11).
//!
//! Every driver merge that `omo land` folds into `reconciled/<queue>` passes
//! the same gate as `omo merge-file`. These tests land concurrent work and read
//! the merged trunk back, so a driver that drops part of one side's change
//! cannot reach trunk silently.

use assert_cmd::Command;
use std::path::Path;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

/// Register workspace `name` with `file = content`, snapshot and submit it as
/// `sub` (auto-approved).
fn submit(root: &Path, name: &str, file: &str, content: &str, sub: &str) {
    let wc = root.join(format!("wc-{name}"));
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join(file), content).unwrap();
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

fn land(root: &Path, sub: &str) -> assert_cmd::assert::Assert {
    omo().args(["land", sub, "--repo"]).arg(root).assert()
}

/// `file` as it stands in `reconciled/trunk`, read through a fresh workspace.
fn landed(root: &Path, file: &str) -> String {
    let wc = root.join("wc-check");
    if !wc.exists() {
        omo()
            .args(["workspace", "add", "check", wc.to_str().unwrap(), "--repo"])
            .arg(root)
            .assert()
            .success();
    }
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
    std::fs::read_to_string(wc.join(file)).unwrap()
}

/// Land `base`, then two concurrent edits of `file` authored on it.
fn concurrent(root: &Path, file: &str, base: &str, w1: &str, w2: &str) {
    omo().arg("init").arg(root).assert().success();
    submit(root, "base", file, base, "s0");
    land(root, "s0").success();
    submit(root, "w1", file, w1, "s1");
    submit(root, "w2", file, w2, "s2");
    land(root, "s1").success();
    land(root, "s2").success();
}

/// Regression: one agent edits a doc comment, another appends a function.
/// The structural driver used to keep the base's doc comment, and `omo land`
/// put that merge on trunk unchecked — the doc edit vanished.
#[test]
fn land_keeps_one_sided_doc_comment_edit() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    concurrent(
        root,
        "lib.rs",
        "/// Greets.\npub fn greet() {}\n",
        "/// Greets the caller politely.\npub fn greet() {}\n",
        "/// Greets.\npub fn greet() {}\n\npub fn wave() {}\n",
    );
    assert_eq!(
        landed(root, "lib.rs"),
        "/// Greets the caller politely.\npub fn greet() {}\n\npub fn wave() {}\n"
    );
}

/// Regression: an attribute added by one agent (attributes sit outside the
/// item's syntax node) was dropped when the other agent added an item.
#[test]
fn land_keeps_one_sided_attribute() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    concurrent(
        root,
        "lib.rs",
        "pub struct S;\n",
        "#[derive(Debug, Clone)]\npub struct S;\n",
        "pub struct S;\n\npub fn make() -> S {\n    S\n}\n",
    );
    assert_eq!(
        landed(root, "lib.rs"),
        "#[derive(Debug, Clone)]\npub struct S;\n\npub fn make() -> S {\n    S\n}\n"
    );
}

/// The headline structural case still lands clean through the gate: two
/// agents append different functions at the same spot.
#[test]
fn land_admits_two_sided_append_by_certificate() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    concurrent(
        root,
        "lib.rs",
        "pub fn a() {}\n",
        "pub fn a() {}\n\npub fn b() {}\n",
        "pub fn a() {}\n\npub fn c() {}\n",
    );
    assert_eq!(
        landed(root, "lib.rs"),
        "pub fn a() {}\n\npub fn b() {}\n\npub fn c() {}\n"
    );
}

/// Two agents inserting different functions in the middle of a file keep
/// their positions (the driver anchors each insertion after its neighbour).
#[test]
fn land_keeps_mid_file_insertions_in_place() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    concurrent(
        root,
        "lib.rs",
        "pub fn a() {}\n\npub fn z() {}\n",
        "pub fn a() {}\n\npub fn x() {}\n\npub fn z() {}\n",
        "pub fn a() {}\n\npub fn y() {}\n\npub fn z() {}\n",
    );
    assert_eq!(
        landed(root, "lib.rs"),
        "pub fn a() {}\n\npub fn x() {}\n\npub fn y() {}\n\npub fn z() {}\n"
    );
}

/// Identical edits by two agents to a non-Rust file land once, clean.
#[test]
fn land_admits_identical_edits_once() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    concurrent(
        root,
        "notes.txt",
        "one\ntwo\nthree\n",
        "one\nTWO\nthree\n",
        "one\nTWO\nthree\n",
    );
    assert_eq!(landed(root, "notes.txt"), "one\nTWO\nthree\n");
}

/// Two agents add a row to one Markdown table, in the order the table has, and a
/// section each at one place (ADR-0040).
#[test]
fn land_keeps_markdown_additions_of_both_sides() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let doc = |rows: &str, sections: &str| {
        format!("# Index\n\n| Id | What |\n|---|---|\n| 1 | a |\n| 2 | b |\n{rows}\n## A\n\na\n{sections}")
    };
    concurrent(
        root,
        "doc.md",
        &doc("", ""),
        &doc("| 4 | d |\n", "\n## D\n\nd\n"),
        &doc("| 3 | c |\n", "\n## C\n\nc\n"),
    );
    let text = landed(root, "doc.md");
    assert!(!text.contains("<<<<<<<"), "{text}");
    assert!(text.contains("| 3 | c |\n| 4 | d |\n"), "{text}");
    assert_eq!(text.matches("\n## C\n\nc\n").count(), 1, "{text}");
    assert_eq!(text.matches("\n## D\n\nd\n").count(), 1, "{text}");
}

/// Two agents that take the same id for different things still conflict.
#[test]
fn land_does_not_guess_between_two_rows_with_one_id() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let doc = |row: &str| format!("| Id | What |\n|---|---|\n| 1 | a |\n{row}");
    concurrent(
        root,
        "doc.md",
        &doc(""),
        &doc("| 2 | b |\n"),
        &doc("| 2 | c |\n"),
    );
    assert!(landed(root, "doc.md").contains("<<<<<<<"));
}
