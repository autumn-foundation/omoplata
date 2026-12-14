//! The persistent landing queue and its single runner (ADR-0020).
//!
//! `omo queue enqueue` puts submissions in line, `queued()` sees them while
//! they wait, and `omo queue run` lands them oldest first through the same
//! gates `omo land` applies, recording a refusal and moving on.

use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::tempdir;

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

const FOO: &str = "fn foo() -> i32 {\n    1\n}\n";
const FOO_A: &str = "fn foo() -> i32 {\n    111\n}\n";
const FOO_B: &str = "fn foo() -> i32 {\n    999\n}\n";

/// Register workspace `name` over `file = content`, snapshot it, and submit it
/// as `sub` (auto-approved unless `pending`).
fn submit_with(root: &Path, name: &str, file: &str, content: &str, sub: &str, pending: bool) {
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
    let mut cmd = omo();
    cmd.args(["submit", sub, "--title", sub, &format!("ws/{name}")]);
    if pending {
        cmd.arg("--pending");
    }
    cmd.arg("--repo").arg(root).assert().success();
}

fn submit(root: &Path, name: &str, file: &str, content: &str, sub: &str) {
    submit_with(root, name, file, content, sub, false);
}

fn queue(root: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    omo()
        .arg("queue")
        .args(args)
        .arg("--repo")
        .arg(root)
        .assert()
}

fn revset(root: &Path, expr: &str) -> String {
    let out = omo()
        .args(["revset", expr, "--repo"])
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn init(root: &Path) {
    omo().arg("init").arg(root).assert().success();
}

#[test]
fn enqueue_then_run_lands_in_order_and_queued_tracks_membership() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "a", "a.txt", "alpha\n", "sub-a");
    submit(root, "b", "b.txt", "beta\n", "sub-b");

    queue(root, &["enqueue", "sub-a", "sub-b"])
        .success()
        .stdout(predicate::str::contains(
            "queued sub-a in trunk as #0 (position 1)",
        ))
        .stdout(predicate::str::contains(
            "queued sub-b in trunk as #1 (position 2)",
        ));
    queue(root, &["pending"])
        .success()
        .stdout(predicate::str::is_match(r"(?s)#0  trunk  sub-a.*#1  trunk  sub-b").unwrap());

    let waiting = revset(root, "queued()");
    assert_eq!(waiting.lines().count(), 2, "{waiting}");
    assert_eq!(waiting, revset(root, "ws/a | ws/b"));
    assert!(revset(root, "landed()").is_empty());

    queue(root, &["run"]).code(0).stdout(
        predicate::str::is_match(r"(?s)#0  trunk  sub-a  landed.*#1  trunk  sub-b  landed")
            .unwrap(),
    );

    assert!(revset(root, "queued()").is_empty());
    assert_eq!(revset(root, "landed()"), waiting);
    queue(root, &["pending", "--history"])
        .success()
        .stdout(predicate::str::contains("no submissions queued"))
        .stdout(predicate::str::contains("#1  trunk  sub-b  landed"));
    // An empty drain is a clean no-op.
    queue(root, &["run"])
        .code(0)
        .stdout(predicate::str::is_empty());
}

#[test]
fn refused_entry_is_recorded_and_runner_keeps_going() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    queue(root, &["add", "strict-q"]).success();
    submit(root, "base", "shared.rs", FOO, "sub0");
    omo()
        .args(["land", "sub0", "--queue", "strict-q", "--repo"])
        .arg(root)
        .assert()
        .success();
    submit(root, "a", "shared.rs", FOO_A, "sub-a");
    submit(root, "b", "shared.rs", FOO_B, "sub-b");
    submit(root, "c", "other.txt", "independent\n", "sub-c");

    queue(
        root,
        &["enqueue", "sub-a", "sub-b", "sub-c", "--queue", "strict-q"],
    )
    .success();
    queue(root, &["run", "--queue", "strict-q"])
        .code(1)
        .stdout(predicate::str::contains("sub-a  landed"))
        .stdout(predicate::str::contains(
            "sub-b  refused: queue strict-q refuses carried",
        ))
        .stdout(predicate::str::contains("sub-c  landed"));
    assert!(revset(root, "queued(strict-q)").is_empty());
    // b never landed on the strict line.
    let landed = revset(root, "landed(strict-q)");
    assert!(!landed.contains(revset(root, "ws/b").trim()));
    assert!(landed.contains(revset(root, "ws/c").trim()));
}

#[test]
fn unapproved_submission_is_refused_when_its_turn_comes() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit_with(root, "a", "a.txt", "alpha\n", "sub-a", true);
    queue(root, &["enqueue", "sub-a"]).success();
    queue(root, &["run", "--json"])
        .code(1)
        .stdout(predicate::str::contains(r#""outcome":"refused""#))
        .stdout(predicate::str::contains(r#""submission":"sub-a""#));
    // Approve and re-enqueue: it lands, with a fresh, larger seq.
    omo()
        .args(["approve", "sub-a", "--by", "rev", "--repo"])
        .arg(root)
        .assert()
        .success();
    queue(root, &["enqueue", "sub-a"])
        .success()
        .stdout(predicate::str::contains("as #1"));
    queue(root, &["run"]).code(0);
}

#[test]
fn enqueue_refuses_duplicates_unknown_queues_and_unknown_submissions() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "a", "a.txt", "alpha\n", "sub-a");
    queue(root, &["enqueue", "sub-a"]).success();
    queue(root, &["enqueue", "sub-a"])
        .code(2)
        .stderr(predicate::str::contains("already queued"));
    queue(root, &["enqueue", "sub-a", "--queue", "nope"])
        .code(2)
        .stderr(predicate::str::contains("unknown queue"));
    queue(root, &["enqueue", "ghost"])
        .code(2)
        .stderr(predicate::str::contains("ghost not found"));
    queue(root, &["run", "--queue", "nope"]).code(2);

    queue(root, &["dequeue", "sub-a"])
        .success()
        .stdout(predicate::str::contains("withdrew sub-a (#0) from trunk"));
    queue(root, &["dequeue", "sub-a"])
        .code(2)
        .stderr(predicate::str::contains("not queued"));
    queue(root, &["pending", "--json"])
        .success()
        .stdout(predicate::str::contains(r#""pending":[]"#));
}

#[test]
fn entry_already_landed_at_its_tip_is_recorded_not_relanded() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "a", "a.txt", "alpha\n", "sub-a");
    queue(root, &["enqueue", "sub-a"]).success();
    // Simulates a runner that landed the entry and died before recording it.
    omo()
        .args(["land", "sub-a", "--repo"])
        .arg(root)
        .assert()
        .success();
    let ops_before = omo()
        .args(["op", "log", "--repo"])
        .arg(root)
        .output()
        .unwrap()
        .stdout;
    queue(root, &["run"])
        .code(0)
        .stdout(predicate::str::contains("already landed in queue trunk"));
    let ops_after = omo()
        .args(["op", "log", "--repo"])
        .arg(root)
        .output()
        .unwrap()
        .stdout;
    assert_eq!(ops_before, ops_after, "recovery wrote no new operations");
}

/// Kill the watcher when the test ends, pass or fail.
struct Watcher(Child);

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn watching_runner_is_exclusive_and_lands_new_entries() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "a", "a.txt", "alpha\n", "sub-a");

    let spawn_watcher = || {
        std::process::Command::new(assert_cmd::cargo::cargo_bin("omo"))
            .args(["queue", "run", "--watch", "--interval-ms", "50", "--repo"])
            .arg(root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut watcher = Watcher(spawn_watcher());

    // Wait until the watcher holds the runner lock: a second runner refuses.
    // A probe below can itself hold the lock at the moment the watcher starts,
    // and the watcher then refuses and exits; start it again when that
    // happens, or every later probe would succeed and the wait never ends.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if watcher.0.try_wait().unwrap().is_some() {
            watcher = Watcher(spawn_watcher());
        }
        let out = omo()
            .args(["queue", "run", "--repo"])
            .arg(root)
            .output()
            .unwrap();
        if out.status.code() == Some(2)
            && String::from_utf8_lossy(&out.stderr).contains("another landing runner")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "watcher never took the runner lock"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    queue(root, &["enqueue", "sub-a"]).success();
    let deadline = Instant::now() + Duration::from_mins(1);
    while !revset(root, "queued()").is_empty() || revset(root, "landed()").is_empty() {
        assert!(Instant::now() < deadline, "watcher never landed sub-a");
        std::thread::sleep(Duration::from_millis(50));
    }
    queue(root, &["pending", "--history"])
        .success()
        .stdout(predicate::str::contains("#0  trunk  sub-a  landed"));
}

/// Review regression: a re-enqueued submission whose workspace has edits not
/// yet snapshotted is landed (with the edits), not short-cut as recovered.
#[test]
fn unsnapshotted_edits_are_landed_not_treated_as_recovered() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "a", "a.txt", "alpha\n", "sub-a");
    omo()
        .args(["land", "sub-a", "--repo"])
        .arg(root)
        .assert()
        .success();
    let first = revset(root, "landed()");
    std::fs::write(root.join("wc-a").join("a.txt"), "alpha two\n").unwrap();
    queue(root, &["enqueue", "sub-a"]).success();
    // Clean, like a direct `omo land` of the same re-edit: the change diffs
    // from its own landed tip, so only the edit is new (ADR-0023). Before that
    // its first landing read as a competing add of `a.txt` and this exited 3.
    queue(root, &["run"])
        .code(0)
        .stdout(predicate::str::contains("already landed").not())
        .stdout(predicate::str::contains("sub-a  landed"));
    let second = revset(root, "landed()");
    assert_ne!(first, second, "the new edit landed");
    assert_eq!(second, revset(root, "ws/a"));
}

/// Review regression: recovering an entry whose landing carried conflict
/// values reports them (and exits 3), not a clean landing.
#[test]
fn recovered_entry_reports_carried_values() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "base", "shared.rs", FOO, "sub0");
    omo()
        .args(["land", "sub0", "--repo"])
        .arg(root)
        .assert()
        .success();
    submit(root, "a", "shared.rs", FOO_A, "sub-a");
    submit(root, "b", "shared.rs", FOO_B, "sub-b");
    omo()
        .args(["land", "sub-a", "--repo"])
        .arg(root)
        .assert()
        .success();
    queue(root, &["enqueue", "sub-b"]).success();
    // The landing happened (carrying a value) but was never recorded.
    omo()
        .args(["land", "sub-b", "--repo"])
        .arg(root)
        .assert()
        .success();
    queue(root, &["run", "--json"])
        .code(3)
        .stdout(predicate::str::contains("already landed"))
        .stdout(predicate::str::contains(r#""carried":1"#));
}

/// Review regression: a landed entry whose workspace directory was deleted
/// is still recovered; the unreadable workspace does not stop the runner.
#[test]
fn deleted_workspace_does_not_block_recovery() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "a", "a.txt", "alpha\n", "sub-a");
    submit(root, "b", "b.txt", "beta\n", "sub-b");
    queue(root, &["enqueue", "sub-a", "sub-b"]).success();
    omo()
        .args(["land", "sub-a", "--repo"])
        .arg(root)
        .assert()
        .success();
    std::fs::remove_dir_all(root.join("wc-a")).unwrap();
    queue(root, &["run"])
        .code(0)
        .stdout(predicate::str::contains(
            "sub-a  landed: Submission sub-a was already landed",
        ))
        .stdout(predicate::str::contains("sub-b  landed"));
}

/// How many times the op log advanced `reconciled/<queue>`: one per landing.
fn landings(root: &Path, queue: &str) -> usize {
    let out = omo()
        .args(["op", "log", "--repo"])
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let needle = format!("reconciled/{queue}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| l.contains(&needle))
        .count()
}

/// ADR-0025: `--batch N` lands contiguous same-queue entries in one landing,
/// with the same per-entry outcomes and the same landed state as one by one.
#[test]
fn batched_runner_lands_disjoint_entries_in_one_landing() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "a", "a.txt", "alpha\n", "sub-a");
    submit(root, "b", "b.txt", "beta\n", "sub-b");
    submit(root, "c", "c.txt", "gamma\n", "sub-c");
    queue(root, &["enqueue", "sub-a", "sub-b", "sub-c"]).success();
    let waiting = revset(root, "queued()");

    queue(root, &["run", "--batch", "8"]).code(0).stdout(
        predicate::str::is_match(
            r"(?s)#0  trunk  sub-a  landed in a batch of 3.*#1  trunk  sub-b  landed in a batch of 3.*#2  trunk  sub-c  landed in a batch of 3",
        )
        .unwrap(),
    );
    assert_eq!(landings(root, "trunk"), 1, "one landing for the batch");
    assert!(revset(root, "queued()").is_empty());
    assert_eq!(revset(root, "landed()"), waiting);
    queue(root, &["pending", "--history", "--json"])
        .success()
        .stdout(predicate::str::contains(r#""batch":3"#));
}

/// ADR-0025 D6: a batch the queue refuses is bisected down to its head, so a
/// bad entry is refused alone and the entries around it still land, exactly
/// the outcomes of the one-by-one runner.
#[test]
fn refused_batch_is_bisected_and_only_the_bad_entry_is_refused() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    queue(root, &["add", "strict-q"]).success();
    submit(root, "base", "shared.rs", FOO, "sub0");
    omo()
        .args(["land", "sub0", "--queue", "strict-q", "--repo"])
        .arg(root)
        .assert()
        .success();
    submit(root, "a", "shared.rs", FOO_A, "sub-a");
    submit(root, "b", "shared.rs", FOO_B, "sub-b");
    submit(root, "c", "other.txt", "independent\n", "sub-c");
    submit(root, "d", "more.txt", "more\n", "sub-d");

    queue(
        root,
        &[
            "enqueue", "sub-a", "sub-b", "sub-c", "sub-d", "--queue", "strict-q",
        ],
    )
    .success();
    queue(root, &["run", "--queue", "strict-q", "--batch", "4"])
        .code(1)
        .stdout(predicate::str::contains("sub-a  landed"))
        .stdout(predicate::str::contains(
            "sub-b  refused: queue strict-q refuses carried",
        ))
        .stdout(predicate::str::contains("sub-c  landed in a batch of 2"))
        .stdout(predicate::str::contains("sub-d  landed in a batch of 2"));
    assert!(revset(root, "queued(strict-q)").is_empty());
    let landed = revset(root, "landed(strict-q)");
    assert!(!landed.contains(revset(root, "ws/b").trim()));
    for ws in ["ws/a", "ws/c", "ws/d"] {
        assert!(landed.contains(revset(root, ws).trim()), "{ws} landed");
    }
}

/// ADR-0025 D3: unfiltered, a batch never spans queues, so a younger trunk
/// entry does not land before an older entry of another queue.
#[test]
fn batch_stops_at_an_entry_of_another_queue() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    queue(root, &["add", "side", "--allow-carried"]).success();
    submit(root, "a", "a.txt", "alpha\n", "sub-a");
    submit(root, "b", "b.txt", "beta\n", "sub-b");
    submit(root, "c", "c.txt", "gamma\n", "sub-c");
    submit(root, "d", "d.txt", "delta\n", "sub-d");
    queue(root, &["enqueue", "sub-a", "sub-b"]).success();
    queue(root, &["enqueue", "sub-c", "--queue", "side"]).success();
    queue(root, &["enqueue", "sub-d"]).success();
    queue(root, &["run", "--batch", "8"]).code(0).stdout(
        predicate::str::is_match(
            r"(?s)#0  trunk  sub-a  landed in a batch of 2.*#1  trunk  sub-b  landed in a batch of 2.*#2  side  sub-c  landed: .*#3  trunk  sub-d  landed: ",
        )
        .unwrap(),
    );
    assert_eq!(landings(root, "trunk"), 2);
}

/// ADR-0025: an entry already landed at its tip (a crashed runner) is not
/// put in a batch; it is recovered on its own turn and the rest still batch.
#[test]
fn batch_stops_before_an_already_landed_entry() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    submit(root, "a", "a.txt", "alpha\n", "sub-a");
    submit(root, "b", "b.txt", "beta\n", "sub-b");
    submit(root, "c", "c.txt", "gamma\n", "sub-c");
    submit(root, "d", "d.txt", "delta\n", "sub-d");
    queue(root, &["enqueue", "sub-a", "sub-b", "sub-c", "sub-d"]).success();
    omo()
        .args(["land", "sub-b", "--repo"])
        .arg(root)
        .assert()
        .success();
    queue(root, &["run", "--batch", "8"])
        .code(0)
        .stdout(predicate::str::contains("sub-a  landed: "))
        .stdout(predicate::str::contains(
            "sub-b  landed: Submission sub-b was already landed",
        ))
        .stdout(predicate::str::contains("sub-c  landed in a batch of 2"))
        .stdout(predicate::str::contains("sub-d  landed in a batch of 2"));
}

#[test]
fn batch_of_zero_is_rejected() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    queue(root, &["run", "--batch", "0"])
        .code(2)
        .stderr(predicate::str::contains("--batch"));
}
