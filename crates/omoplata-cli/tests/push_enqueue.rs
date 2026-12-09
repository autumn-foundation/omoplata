//! Queueing a pushed submission on the landing authority (ADR-0026).
//!
//! `omo push --enqueue` hands work to a remote's landing queue instead of
//! landing it on the spot; the remote's runner (`omo queue run`) lands it
//! later. These tests drive the real `omo` binary over both transports (a
//! local path, and HTTP through a stand-in forge that calls
//! [`omoplata_cli::sync::respond`]) and check W1-W6 of
//! `verus/omoplata_push_queue_model.rs` against real repositories.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::{tempdir, TempDir};

const FOO: &str = "fn foo() -> i32 {\n    1\n}\n";
const FOO_2: &str = "fn foo() -> i32 {\n    2\n}\n";

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

fn init(root: &Path) {
    omo().arg("init").arg(root).assert().success();
}

/// Register workspace `name` over `lib.rs = content`, snapshot it, and
/// submit it as `sub` (approved unless `pending`).
fn submit(root: &Path, name: &str, content: &str, sub: &str, pending: bool) {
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
    let mut cmd = omo();
    cmd.args(["submit", sub, "--title", sub, &format!("ws/{name}")]);
    if pending {
        cmd.arg("--pending");
    }
    cmd.arg("--repo").arg(root).assert().success();
}

/// Edit workspace `name`'s file and snapshot, moving `ws/<name>` to a new tip.
fn edit(root: &Path, name: &str, content: &str) {
    std::fs::write(root.join(format!("wc-{name}")).join("lib.rs"), content).unwrap();
    omo()
        .args(["stack", "--workspace", name, "--repo"])
        .arg(root)
        .assert()
        .success();
}

fn run(root: &Path, args: &[&str]) -> std::process::Output {
    omo().args(args).arg("--repo").arg(root).output().unwrap()
}

fn stdout(root: &Path, args: &[&str]) -> String {
    let out = run(root, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn refs(root: &Path) -> String {
    stdout(root, &["ref", "list"])
}

fn ref_value(root: &Path, name: &str) -> Option<String> {
    refs(root)
        .lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(n, _)| *n == name)
        .map(|(_, c)| c.trim().to_owned())
}

fn queue_file(root: &Path) -> String {
    std::fs::read_to_string(root.join(".omoplata").join("landing-queue.json")).unwrap_or_default()
}

// --- a stand-in HTTP forge ----------------------------------------------------

fn read_request(stream: &mut TcpStream) -> (String, String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "client closed early");
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap().split_whitespace();
    let method = first.next().unwrap().to_owned();
    let path = first.next().unwrap().to_owned();
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.trim().parse().unwrap());
    let mut body = buf[end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    (method, path, body)
}

fn write_reply(stream: &mut TcpStream, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
}

/// Serve `repo` over HTTP; `legacy` answers 404 to every route an
/// ADR-0026 server adds, like a server that predates it.
fn spawn_forge(repo: PathBuf, legacy: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let repo = repo.clone();
            std::thread::spawn(move || {
                let (method, path, body) = read_request(&mut stream);
                if legacy && matches!(path.as_str(), "/enqueue" | "/dequeue" | "/queue") {
                    return write_reply(&mut stream, 404, b"");
                }
                let reply = omoplata_cli::sync::respond(&repo, &method, &path, &body);
                write_reply(&mut stream, reply.status, &reply.body);
            });
        }
    });
    format!("http://{addr}")
}

/// A client repository with `origin` registered at `url`.
fn client(url: &str) -> TempDir {
    let dir = tempdir().unwrap();
    init(dir.path());
    omo()
        .args(["remote", "add", "origin", url, "--repo"])
        .arg(dir.path())
        .assert()
        .success();
    dir
}

/// The authority repository and the two ways to address it.
enum Transport {
    Path,
    Http,
}

fn authority(t: &Transport) -> (TempDir, String) {
    let dir = tempdir().unwrap();
    init(dir.path());
    let url = match t {
        Transport::Path => dir.path().to_str().unwrap().to_owned(),
        Transport::Http => spawn_forge(dir.path().to_owned(), false),
    };
    (dir, url)
}

// --- the tests ----------------------------------------------------------------

fn queued_push_lands_only_when_the_remote_runner_runs(t: &Transport) {
    let (auth, url) = authority(t);
    let a = auth.path();
    let c = client(&url);
    let b = c.path();
    submit(b, "wd", FOO, "sub-a", false);

    omo()
        .args(["push", "origin", "sub-a", "--enqueue", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "queued in trunk as #0 (position 1)",
        ));

    // W5: waiting at the pushed tip, recorded, and not landed yet.
    let before = refs(a);
    assert!(before.contains("ws/wd"), "{before}");
    assert!(!before.contains("public/trunk/ws/wd"), "{before}");
    assert!(a.join(".omoplata/submissions/sub-a.json").exists());
    let remote_view = stdout(b, &["queue", "pending", "--remote", "origin"]);
    assert!(remote_view.contains("#0  trunk  sub-a"), "{remote_view}");

    // W2: a retry (say, after a lost reply) changes nothing and says where it is.
    omo()
        .args(["push", "origin", "sub-a", "--enqueue", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("already queued in trunk as #0"));
    let lq = queue_file(a);
    assert_eq!(lq.matches("sub-a").count(), 1, "{lq}");
    assert_eq!(refs(a), before);

    // The remote's runner lands it through the queue's policy.
    omo()
        .args(["queue", "run", "--repo"])
        .arg(a)
        .assert()
        .success();
    assert!(refs(a).contains("public/trunk/ws/wd"));
    let history = stdout(b, &["queue", "pending", "--remote", "origin", "--history"]);
    assert!(history.contains("no submissions queued"), "{history}");
    assert!(history.contains("sub-a  landed"), "{history}");
}

#[test]
fn queued_push_over_a_path_lands_when_the_runner_runs() {
    queued_push_lands_only_when_the_remote_runner_runs(&Transport::Path);
}

#[test]
fn queued_push_over_http_lands_when_the_runner_runs() {
    queued_push_lands_only_when_the_remote_runner_runs(&Transport::Http);
}

fn waiting_tips_are_frozen_until_withdrawn(t: &Transport) {
    let (auth, url) = authority(t);
    let a = auth.path();
    let c = client(&url);
    let b = c.path();
    submit(b, "wd", FOO, "sub-a", false);
    omo()
        .args(["push", "origin", "sub-a", "--enqueue", "--repo"])
        .arg(b)
        .assert()
        .success();
    let before = refs(a);
    let lq_before = queue_file(a);

    // W1: the author edits and pushes again while the entry waits: refused,
    // and neither the refs nor the queue move.
    edit(b, "wd", FOO_2);
    omo()
        .args(["push", "origin", "sub-a", "--enqueue", "--repo"])
        .arg(b)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "change ws/wd belongs to submission sub-a",
        ));
    // A synchronous push is held to the same freeze.
    omo()
        .args(["push", "origin", "sub-a", "--repo"])
        .arg(b)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "cannot move until it leaves the queue",
        ));
    assert_eq!(refs(a), before);
    assert_eq!(queue_file(a), lq_before);

    // Withdraw it from the remote, then the new tip is accepted.
    omo()
        .args(["queue", "dequeue", "sub-a", "--remote", "origin", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("withdrew sub-a (#0) from trunk"));
    omo()
        .args(["push", "origin", "sub-a", "--enqueue", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("queued in trunk as #1"));
    assert_ne!(refs(a), before);
    omo()
        .args(["queue", "run", "--repo"])
        .arg(a)
        .assert()
        .success();
    // What landed is the new tip, the client's current `ws/wd`.
    assert_eq!(ref_value(a, "public/trunk/ws/wd"), ref_value(b, "ws/wd"));
}

#[test]
fn waiting_tips_are_frozen_over_a_path() {
    waiting_tips_are_frozen_until_withdrawn(&Transport::Path);
}

#[test]
fn waiting_tips_are_frozen_over_http() {
    waiting_tips_are_frozen_until_withdrawn(&Transport::Http);
}

#[test]
fn an_unapproved_push_is_refused_at_the_door() {
    let (auth, url) = authority(&Transport::Http);
    let a = auth.path();
    let c = client(&url);
    let b = c.path();
    submit(b, "wd", FOO, "sub-p", true);
    let before = refs(a);
    omo()
        .args(["push", "origin", "sub-p", "--enqueue", "--repo"])
        .arg(b)
        .assert()
        .failure()
        .stderr(predicate::str::contains("not approved"));
    // W2: nothing recorded.
    assert_eq!(refs(a), before);
    assert!(!queue_file(a).contains("sub-p"));
    assert!(!a.join(".omoplata/submissions/sub-p.json").exists());
}

#[test]
fn a_server_without_queued_pushes_is_reported_not_landed_on() {
    let dir = tempdir().unwrap();
    let a = dir.path();
    init(a);
    let url = spawn_forge(a.to_owned(), true);
    let c = client(&url);
    let b = c.path();
    submit(b, "wd", FOO, "sub-a", false);
    omo()
        .args(["push", "origin", "sub-a", "--enqueue", "--repo"])
        .arg(b)
        .assert()
        .failure()
        .stderr(predicate::str::contains("predates queued pushes"));
    assert!(!refs(a).contains("public/trunk/ws/wd"));
    omo()
        .args(["queue", "pending", "--remote", "origin", "--repo"])
        .arg(b)
        .assert()
        .failure()
        .stderr(predicate::str::contains("does not serve its landing queue"));
}

#[test]
fn the_queue_route_serves_the_landing_queue() {
    let dir = tempdir().unwrap();
    let a = dir.path();
    init(a);
    let reply = omoplata_cli::sync::respond(a, "GET", "/queue", b"");
    assert_eq!(reply.status, 200);
    let v: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(v["pending"], serde_json::json!([]));
    let reply = omoplata_cli::sync::respond(
        a,
        "POST",
        "/dequeue",
        br#"{"submission":"x","queue":"trunk"}"#,
    );
    let v: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(v["ok"], serde_json::json!(false));
    assert!(v["message"].as_str().unwrap().contains("not queued"), "{v}");
}
