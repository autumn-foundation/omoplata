//! `omo resolve` (#33): enumerate carried values repo-wide, show base / onto /
//! mine for one definition, apply a resolution that is recorded in the op log
//! and landed through the queue, and verify clearance from a fresh
//! materialization.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::Path;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

fn base_src() -> String {
    "pub fn greeting() -> &'static str { \"hello\" }\npub fn other() -> u32 { 1 }\n".to_owned()
}

fn edit(greeting: &str, other: u32) -> String {
    format!(
        "pub fn greeting() -> &'static str {{ \"{greeting}\" }}\npub fn other() -> u32 {{ {other} }}\n"
    )
}

fn submit_file(root: &Path, name: &str, file: &str, content: &str, sub: &str) {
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

fn land(root: &Path, sub: &str) {
    omo()
        .args(["land", sub, "--repo"])
        .arg(root)
        .assert()
        .success();
}

/// Base lands; w1 and w2 both edit `greeting` (and, when `both`, `other` too);
/// both land on the permissive trunk, so `reconciled/trunk` carries values.
fn carrying(root: &Path, both: bool) {
    omo().arg("init").arg(root).assert().success();
    submit_file(root, "base", "lib.rs", &base_src(), "s0");
    land(root, "s0");
    let (o1, o2) = if both { (2, 3) } else { (1, 1) };
    submit_file(root, "w1", "lib.rs", &edit("hello from w1", o1), "s1");
    submit_file(root, "w2", "lib.rs", &edit("hello from w2", o2), "s2");
    land(root, "s1");
    land(root, "s2");
}

fn stdout_json(cmd: &mut Command, code: i32) -> serde_json::Value {
    let out = cmd.assert().code(code).get_output().stdout.clone();
    serde_json::from_slice(&out)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}", String::from_utf8_lossy(&out)))
}

/// The landed `lib.rs` in `reconciled/trunk`, read through a fresh workspace.
fn landed_lib(root: &Path) -> String {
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
    std::fs::read_to_string(wc.join("lib.rs")).unwrap()
}

#[test]
fn list_enumerates_values_per_definition_without_a_workspace() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    carrying(root, true);
    let v = stdout_json(
        omo()
            .args(["resolve", "list", "--json", "--repo"])
            .arg(root),
        3,
    );
    assert_eq!(v["count"], 2, "{v}");
    let defs: Vec<&str> = v["values"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["definition"].as_str().unwrap())
        .collect();
    assert_eq!(defs, ["greeting", "other"]);
    for x in v["values"].as_array().unwrap() {
        assert_eq!(x["queue"], "trunk");
        assert_eq!(x["path"], "lib.rs");
    }
    omo()
        .args(["resolve", "list", "--repo"])
        .arg(root)
        .assert()
        .code(3)
        .stdout(predicate::str::contains("[trunk] lib.rs greeting"))
        .stdout(predicate::str::contains("[trunk] lib.rs other"));
}

#[test]
fn show_presents_base_onto_and_mine_labeled_for_one_definition() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    carrying(root, true);
    let out = omo()
        .args(["resolve", "show", "lib.rs", "--def", "greeting", "--repo"])
        .arg(root)
        .assert()
        .code(3)
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    let base = text.find("--- base").unwrap();
    let onto = text.find("--- onto").unwrap();
    let mine = text.find("--- mine (incoming change ws/w2").unwrap();
    assert!(base < onto && onto < mine, "{text}");
    assert!(text[base..onto].contains("\"hello\""), "{text}");
    assert!(text[onto..mine].contains("hello from w1"), "{text}");
    assert!(text[mine..].contains("hello from w2"), "{text}");
    // Only the one definition, not the whole file.
    assert!(!text.contains("fn other"), "{text}");

    let v = stdout_json(
        omo()
            .args([
                "resolve", "show", "lib.rs", "--def", "greeting", "--json", "--repo",
            ])
            .arg(root),
        3,
    );
    assert_eq!(v["provenance"], true);
    assert_eq!(v["change"], "ws/w2");
    assert!(v["base"].as_str().unwrap().contains("\"hello\""));
    assert!(v["onto"][0].as_str().unwrap().contains("hello from w1"));
    assert!(v["mine"][0].as_str().unwrap().contains("hello from w2"));
}

#[test]
fn apply_take_onto_records_op_lands_and_verifies_one_value_only() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    carrying(root, true);
    let v = stdout_json(
        omo()
            .args([
                "resolve", "apply", "lib.rs", "--def", "greeting", "--take", "onto", "--json",
                "--repo",
            ])
            .arg(root),
        0,
    );
    assert_eq!(v["landed"], true);
    assert_eq!(v["verified"], true);
    assert_eq!(v["choice"], "take onto");
    // The other definition's value is untouched (R2).
    assert_eq!(v["remaining"], 1);
    assert_eq!(v["land"]["reconciled"]["carried"], 1);

    let landed = landed_lib(root);
    assert!(landed.contains("\"hello from w1\""), "{landed}");
    assert!(!landed.contains("hello from w2"), "{landed}");
    assert_eq!(landed.matches("<<<<<<<").count(), 1, "{landed}");

    // The resolution is an operation in the op log.
    omo()
        .args(["op", "log", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "resolve [trunk] lib.rs greeting (take onto)",
        ));
    // And the queue now lists only the remaining value.
    let v = stdout_json(
        omo()
            .args(["resolve", "list", "--json", "--repo"])
            .arg(root),
        3,
    );
    assert_eq!(v["count"], 1);
    assert_eq!(v["values"][0]["definition"], "other");
}

#[test]
fn apply_take_mine_then_last_value_clears_the_queue() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    carrying(root, false);
    omo()
        .args(["resolve", "apply", "lib.rs", "--take", "mine", "--repo"])
        .arg(root)
        .assert()
        .code(0)
        .stdout(predicate::str::contains("verified"))
        .stdout(predicate::str::contains("0 value(s) remain"));
    let landed = landed_lib(root);
    assert!(landed.contains("hello from w2"), "{landed}");
    omo()
        .args(["conflicts", "--repo"])
        .arg(root)
        .assert()
        .code(0);
}

#[test]
fn apply_with_an_edit_file_and_stdin() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    carrying(root, true);
    let edit_file = root.join("greeting.rs");
    std::fs::write(
        &edit_file,
        "pub fn greeting() -> &'static str { \"hello from both\" }\n",
    )
    .unwrap();
    omo()
        .args(["resolve", "apply", "lib.rs", "--def", "greeting", "--with"])
        .arg(&edit_file)
        .arg("--repo")
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("(edit)"));
    omo()
        .args([
            "resolve", "apply", "lib.rs", "--def", "other", "--with", "-", "--repo",
        ])
        .arg(root)
        .write_stdin("pub fn other() -> u32 { 5 }\n")
        .assert()
        .success();
    let landed = landed_lib(root);
    assert_eq!(
        landed,
        "pub fn greeting() -> &'static str { \"hello from both\" }\npub fn other() -> u32 { 5 }\n"
    );
}

#[test]
fn empty_resolution_is_refused_and_records_nothing() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    carrying(root, false);
    let empty = root.join("empty.rs");
    std::fs::write(&empty, "").unwrap();
    let before = omo()
        .args(["op", "log", "--repo"])
        .arg(root)
        .assert()
        .get_output()
        .stdout
        .clone();
    omo()
        .args(["resolve", "apply", "lib.rs", "--with"])
        .arg(&empty)
        .arg("--repo")
        .arg(root)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("delete both sides"));
    let after = omo()
        .args(["op", "log", "--repo"])
        .arg(root)
        .assert()
        .get_output()
        .stdout
        .clone();
    assert_eq!(
        before, after,
        "a refused resolution must not touch the op log"
    );

    // With explicit permission the value (the whole definition) is deleted.
    omo()
        .args(["resolve", "apply", "lib.rs", "--allow-delete", "--with"])
        .arg(&empty)
        .arg("--repo")
        .arg(root)
        .assert()
        .success();
    assert_eq!(landed_lib(root), "pub fn other() -> u32 { 1 }\n");
}

#[test]
fn ambiguous_selection_asks_for_an_index() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    carrying(root, true);
    omo()
        .args(["resolve", "apply", "lib.rs", "--take", "onto", "--repo"])
        .arg(root)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--index"))
        .stderr(predicate::str::contains("index 1: other"));
    omo()
        .args([
            "resolve", "apply", "lib.rs", "--take", "onto", "--def", "nope", "--repo",
        ])
        .arg(root)
        .assert()
        .code(2);
    // Index selection works and must agree with --def when both are given.
    omo()
        .args([
            "resolve", "show", "lib.rs", "--index", "1", "--def", "greeting", "--repo",
        ])
        .arg(root)
        .assert()
        .code(2);
    omo()
        .args([
            "resolve", "apply", "lib.rs", "--index", "1", "--take", "mine", "--repo",
        ])
        .arg(root)
        .assert()
        .success();
    assert!(landed_lib(root).contains("pub fn other() -> u32 { 3 }"));
}

#[test]
fn take_and_with_are_mutually_exclusive_and_one_is_required() {
    omo().args(["resolve", "apply", "lib.rs"]).assert().code(2);
    omo()
        .args([
            "resolve", "apply", "lib.rs", "--take", "onto", "--with", "x",
        ])
        .assert()
        .code(2);
}

#[test]
fn pending_records_and_submits_without_landing() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    carrying(root, false);
    let v = stdout_json(
        omo()
            .args([
                "resolve",
                "apply",
                "lib.rs",
                "--take",
                "onto",
                "--pending",
                "--json",
                "--repo",
            ])
            .arg(root),
        0,
    );
    assert_eq!(v["landed"], false);
    let sub = v["submission"].as_str().unwrap().to_owned();
    // Still carried until the submission is approved and landed.
    omo()
        .args(["conflicts", "--repo"])
        .arg(root)
        .assert()
        .code(3);
    omo()
        .args(["land", &sub, "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("not approved"));
    omo()
        .args(["approve", &sub, "--repo"])
        .arg(root)
        .assert()
        .success();
    land(root, &sub);
    omo()
        .args(["conflicts", "--repo"])
        .arg(root)
        .assert()
        .code(0);
}

#[test]
fn resolves_a_line_driver_value_in_a_non_rust_file() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    submit_file(root, "base", "notes.txt", "alpha\nbeta\ngamma\n", "s0");
    land(root, "s0");
    submit_file(root, "w1", "notes.txt", "alpha\nBETA-1\ngamma\n", "s1");
    submit_file(root, "w2", "notes.txt", "alpha\nBETA-2\ngamma\n", "s2");
    land(root, "s1");
    land(root, "s2");
    let v = stdout_json(
        omo()
            .args(["resolve", "list", "--json", "--repo"])
            .arg(root),
        3,
    );
    assert_eq!(v["count"], 1, "{v}");
    assert_eq!(v["values"][0]["path"], "notes.txt");
    assert_eq!(v["values"][0]["definition"], serde_json::Value::Null);
    omo()
        .args(["resolve", "apply", "notes.txt", "--take", "mine", "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["conflicts", "--repo"])
        .arg(root)
        .assert()
        .code(0);
}

/// Two values in one file can have the same sides. Resolving one leaves the
/// other, which is not a sign that the resolution failed.
#[test]
fn apply_tells_values_with_the_same_sides_apart() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    let text = |n: u32| format!("a\n{n}\nb\nc\nd\n{n}\ne\n");
    submit_file(root, "base", "notes.txt", &text(1), "s0");
    land(root, "s0");
    submit_file(root, "w1", "notes.txt", &text(2), "s1");
    submit_file(root, "w2", "notes.txt", &text(3), "s2");
    land(root, "s1");
    land(root, "s2");
    let apply = ["resolve", "apply", "notes.txt", "--index", "0", "--take"];
    let v = stdout_json(
        omo()
            .args(apply)
            .args(["onto", "--json", "--repo"])
            .arg(root),
        0,
    );
    assert_eq!(v["verified"], true, "{v}");
    assert_eq!(v["remaining"], 1, "{v}");
    omo()
        .args(apply)
        .args(["mine", "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["conflicts", "--repo"])
        .arg(root)
        .assert()
        .code(0);
}

/// Taking the side that deleted a definition leaves nothing of it, not even an
/// empty line, whether the definition is an item or a member.
#[test]
fn taking_a_deletion_in_a_rust_file_leaves_no_blank_line() {
    let cases = [
        ("fn a() {}\n", "fn x() -> u8 { N }\n", "fn z() {}\n"),
        (
            "impl Q {\n    fn a() {}\n",
            "    fn x() -> u8 { N }\n",
            "    fn z() {}\n}\n",
        ),
    ];
    for (above, item, below) in cases {
        for (first, take) in [(true, "onto"), (false, "mine")] {
            let dir = tempdir().unwrap();
            let root = dir.path();
            omo().arg("init").arg(root).assert().success();
            let with = |n: &str| format!("{above}{}{below}", item.replace('N', n));
            let without = format!("{above}{below}");
            submit_file(root, "base", "lib.rs", &with("1"), "s0");
            land(root, "s0");
            let (one, two) = if first {
                (without.clone(), with("2"))
            } else {
                (with("2"), without.clone())
            };
            submit_file(root, "w1", "lib.rs", &one, "s1");
            submit_file(root, "w2", "lib.rs", &two, "s2");
            land(root, "s1");
            land(root, "s2");
            omo()
                .args(["resolve", "apply", "lib.rs", "--take", take])
                .args(["--allow-delete", "--repo"])
                .arg(root)
                .assert()
                .success();
            assert_eq!(landed_lib(root), without, "taking {take}");
        }
    }
}

#[test]
fn apply_on_a_queue_without_values_or_head_errors() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    omo()
        .args(["resolve", "apply", "lib.rs", "--take", "onto", "--repo"])
        .arg(root)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("no reconciled head"));
    submit_file(root, "base", "lib.rs", &base_src(), "s0");
    land(root, "s0");
    omo()
        .args(["resolve", "apply", "lib.rs", "--take", "onto", "--repo"])
        .arg(root)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("carries no conflict values"));
}
