//! Strict-queue (`carried=refused`) gate semantics — issue #36.
//!
//! The gate refuses a landing whenever the queue would end up **holding**
//! conflict values, whichever way they got there:
//!
//! * **produced** — reconciling the landing against the queue's *own* merged
//!   base yields a conflict value;
//! * **arriving** — the submission's content already contains a conflict value,
//!   because its working copy was checked out from a state that carries one.
//!   (Typing marker text into a file does not make one; see
//!   `conflict_values.rs`.)
//!
//! Carrying is therefore relative to the *target queue's* base, not a property
//! of the submission alone: content that carries on `trunk` can land clean on a
//! queue whose base never saw the competing edit (the pilot observation in
//! #36). Both paths apply to every file type, not only Rust, and to every way
//! content enters a queue (`land`, `backport`).

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

const FOO: &str = "fn foo() -> i32 {\n    1\n}\n";
const FOO_A: &str = "fn foo() -> i32 {\n    111\n}\n";
const FOO_B: &str = "fn foo() -> i32 {\n    999\n}\n";

/// Register workspace `name` over a fresh dir holding `file = content`,
/// snapshot it, and submit it (auto-approved) as `sub`.
fn submit(root: &std::path::Path, name: &str, file: &str, content: &str, sub: &str) {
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

fn land(root: &std::path::Path, sub: &str, queue: &str) -> assert_cmd::assert::Assert {
    omo()
        .args(["land", sub, "--queue", queue, "--repo"])
        .arg(root)
        .assert()
}

fn init_with_strict(root: &std::path::Path) {
    omo().arg("init").arg(root).assert().success();
    omo()
        .args(["queue", "add", "strict-q", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("carried=refused"));
}

/// Produced, Rust: two incompatible edits to one definition, both authored on
/// the strict queue's own base. The second landing would produce a carried
/// value, so it is refused and nothing moves.
#[test]
fn strict_land_refuses_produced_rust_conflict_on_own_base() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_with_strict(root);
    submit(root, "base", "shared.rs", FOO, "sub0");
    land(root, "sub0", "strict-q").success();

    submit(root, "a", "shared.rs", FOO_A, "sub-a");
    submit(root, "b", "shared.rs", FOO_B, "sub-b");
    land(root, "sub-a", "strict-q").success();
    land(root, "sub-b", "strict-q")
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
}

/// The #36 pilot shape: the same content carries on permissive `trunk` but
/// lands **clean** on a strict queue whose base never saw the competing edit.
/// This is intended — carrying is judged against the target queue's base.
#[test]
fn strict_land_is_clean_when_queue_base_lacks_competing_edit() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_with_strict(root);
    submit(root, "base", "shared.rs", FOO, "sub0");
    land(root, "sub0", "trunk").success();
    land(root, "sub0", "strict-q").success();

    submit(root, "a", "shared.rs", FOO_A, "sub-a");
    submit(root, "b", "shared.rs", FOO_B, "sub-b");
    land(root, "sub-a", "trunk").success();
    // On trunk, b collides with a: carried (permissive queue lands it).
    land(root, "sub-b", "trunk")
        .success()
        .stderr(predicate::str::contains("carrying 1 conflict value(s)"));
    // strict-q only has the base: b is a clean edit there.
    land(root, "sub-b", "strict-q")
        .success()
        .stderr(predicate::str::contains("carrying 0 conflict value(s)"));
}

/// Produced, non-Rust: the line driver's conflicts must count as carried
/// values too, or a strict queue silently lands marker soup.
#[test]
fn strict_land_refuses_produced_non_rust_conflict() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_with_strict(root);
    submit(root, "base", "notes.txt", "alpha\nbeta\ngamma\n", "sub0");
    land(root, "sub0", "strict-q").success();

    submit(root, "a", "notes.txt", "alpha\nBETA-A\ngamma\n", "sub-a");
    submit(root, "b", "notes.txt", "alpha\nBETA-B\ngamma\n", "sub-b");
    land(root, "sub-a", "strict-q").success();
    land(root, "sub-b", "strict-q")
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"))
        .stderr(predicate::str::contains("notes.txt"));
}

/// Permissive trunk reports the non-Rust carried value instead of
/// "1 carrying 0 conflict value(s)".
#[test]
fn trunk_counts_non_rust_carried_values() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    omo().arg("init").arg(root).assert().success();
    submit(root, "base", "notes.txt", "alpha\nbeta\ngamma\n", "sub0");
    land(root, "sub0", "trunk").success();
    submit(root, "a", "notes.txt", "alpha\nBETA-A\ngamma\n", "sub-a");
    submit(root, "b", "notes.txt", "alpha\nBETA-B\ngamma\n", "sub-b");
    land(root, "sub-a", "trunk").success();
    land(root, "sub-b", "trunk")
        .success()
        .stderr(predicate::str::contains("1 carrying 1 conflict value(s)"));
}

/// Carry a conflict on permissive `trunk`, check that head out, and submit the
/// checkout as `sub-c`.
fn submit_checkout_of_conflict(root: &std::path::Path, file: &str, versions: [&str; 3]) {
    let [base, a, b] = versions;
    submit(root, "base", file, base, "sub0");
    land(root, "sub0", "trunk").success();
    submit(root, "a", file, a, "sub-a");
    submit(root, "b", file, b, "sub-b");
    land(root, "sub-a", "trunk").success();
    land(root, "sub-b", "trunk").success();
    omo()
        .args(["workspace", "add", "c"])
        .arg(root.join("wc-c"))
        .args(["--from", "reconciled/trunk", "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["submit", "sub-c", "--title", "c", "ws/c", "--repo"])
        .arg(root)
        .assert()
        .success();
}

/// Arriving, non-Rust: content that already holds a conflict value is refused
/// by a strict queue even when it reconciles clean.
#[test]
fn strict_land_refuses_arriving_non_rust_conflict_value() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_with_strict(root);
    let line = |l: &str| format!("alpha\n{l}\ngamma\n");
    let versions = [line("beta"), line("BETA-A"), line("BETA-B")];
    submit_checkout_of_conflict(root, "notes.txt", versions.each_ref().map(String::as_str));
    land(root, "sub-c", "strict-q")
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
}

/// Arriving, Rust: the same for a Rust file.
#[test]
fn strict_land_refuses_arriving_rust_conflict_value() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_with_strict(root);
    submit_checkout_of_conflict(root, "shared.rs", [FOO, FOO_A, FOO_B]);
    land(root, "sub-c", "strict-q")
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));
}

/// Backport is a way into a queue too: backporting a change that collides with
/// the strict queue's own base must be refused, not land unreconciled.
#[test]
fn strict_backport_refuses_conflict_with_target_base() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_with_strict(root);
    submit(root, "base", "shared.rs", FOO, "sub0");
    land(root, "sub0", "trunk").success();
    land(root, "sub0", "strict-q").success();

    submit(root, "a", "shared.rs", FOO_A, "sub-a");
    submit(root, "b", "shared.rs", FOO_B, "sub-b");
    land(root, "sub-a", "trunk").success();
    land(root, "sub-b", "trunk").success(); // carried on permissive trunk

    omo()
        .args(["backport", "sub-a", "--to", "strict-q", "--repo"])
        .arg(root)
        .assert()
        .success();
    omo()
        .args(["backport", "sub-b", "--to", "strict-q", "--repo"])
        .arg(root)
        .assert()
        .failure()
        .stderr(predicate::str::contains("refuses carried conflict values"));

    // A refused backport mutates nothing: b never reaches strict-q.
    omo()
        .args(["ref", "list", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("public/strict-q/ws/a"))
        .stdout(predicate::str::contains("public/strict-q/ws/b ").not());
}

/// A backport advances the target queue's merged trunk, so the queue's
/// reconciled head reflects what was backported.
#[test]
fn backport_advances_target_reconciled_head() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_with_strict(root);
    submit(root, "base", "shared.rs", FOO, "sub0");
    land(root, "sub0", "trunk").success();
    omo()
        .args(["backport", "sub0", "--to", "strict-q", "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("reconciled/strict-q"));
}
