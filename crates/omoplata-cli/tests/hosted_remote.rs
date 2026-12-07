//! A repository hosted under a URL path by a forge (ADR-0017).
//!
//! The "forge" here is a tiny HTTP server that mounts one repository at
//! `/omo/acme/app`, checks its own bearer token, strips the mount prefix and
//! hands the request to the library's [`omoplata_cli::sync::respond`]. The
//! real `omo` binary then pushes to and fetches from
//! `http://127.0.0.1:<port>/omo/acme/app`, which `omo` could not address
//! before (it dropped any path).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::tempdir;

const FOO: &str = "fn foo() -> i32 {\n    1\n}\n";
const BAR: &str = "fn bar() -> i32 {\n    2\n}\n";
const MOUNT: &str = "/omo/acme/app";
const TOKEN: &str = "forge-pat";

fn omo() -> Command {
    Command::cargo_bin("omo").unwrap()
}

fn workspace_submit(root: &Path, name: &str, content: &str, sub: &str) {
    let wc = root.join(format!("wc-{name}"));
    std::fs::create_dir_all(&wc).unwrap();
    std::fs::write(wc.join("shared.rs"), content).unwrap();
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

/// Read one HTTP/1.1 request: `(method, path, authorization, body)`.
fn read_request(stream: &mut TcpStream) -> (String, String, Option<String>, Vec<u8>) {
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
    let mut length = 0usize;
    let mut auth = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                length = v.trim().parse().unwrap();
            } else if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_owned());
            }
        }
    }
    let mut body = buf[end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    (method, path, auth, body)
}

fn write_reply(stream: &mut TcpStream, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
}

/// Start the stand-in forge over `repo`; returns the repository's remote URL.
fn spawn_forge(repo: PathBuf) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let repo = repo.clone();
            std::thread::spawn(move || {
                let (method, path, auth, body) = read_request(&mut stream);
                if auth.as_deref() != Some(&format!("Bearer {TOKEN}")) {
                    return write_reply(&mut stream, 401, b"");
                }
                let Some(rest) = path.strip_prefix(MOUNT) else {
                    return write_reply(&mut stream, 404, b"");
                };
                let reply = omoplata_cli::sync::respond(&repo, &method, rest, &body);
                write_reply(&mut stream, reply.status, &reply.body);
            });
        }
    });
    format!("http://{addr}{MOUNT}/")
}

#[test]
fn push_and_fetch_against_a_repository_mounted_under_a_path() {
    let hosted = tempdir().unwrap();
    omo().arg("init").arg(hosted.path()).assert().success();
    let url = spawn_forge(hosted.path().to_owned());

    // A client registers the hosted repository with its forge token and pushes.
    let client = tempdir().unwrap();
    let b = client.path();
    omo().arg("init").arg(b).assert().success();
    omo()
        .args(["remote", "add", "origin", &url, "--token", TOKEN, "--repo"])
        .arg(b)
        .assert()
        .success();
    workspace_submit(b, "wd", &format!("{FOO}{BAR}"), "sub-b");
    omo()
        .args(["push", "origin", "sub-b", "--repo"])
        .arg(b)
        .assert()
        .success()
        .stdout(predicate::str::contains("landed in queue trunk"));

    // The hosted repository landed it through its own policy.
    omo()
        .args(["ref", "list", "--repo"])
        .arg(hosted.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("public/ws/wd"));

    // Another client fetches the landed state through the same path.
    let other = tempdir().unwrap();
    let c = other.path();
    omo().arg("init").arg(c).assert().success();
    omo()
        .args(["fetch", &url, "--repo"])
        .arg(c)
        .env("OMO_TOKEN", TOKEN)
        .assert()
        .success()
        .stdout(predicate::str::contains("into remotes/"));
    omo()
        .args(["ref", "list", "--repo"])
        .arg(c)
        .assert()
        .success()
        .stdout(predicate::str::contains("public/ws/wd"));

    // The forge's own auth applies: no token, no access.
    omo()
        .args(["fetch", &url, "--repo"])
        .arg(c)
        .env_remove("OMO_TOKEN")
        .assert()
        .failure()
        .stderr(predicate::str::contains("401"));
}

#[test]
fn respond_answers_the_protocol_without_a_socket() {
    let hosted = tempdir().unwrap();
    omo().arg("init").arg(hosted.path()).assert().success();
    let refs = omoplata_cli::sync::respond(hosted.path(), "GET", "/refs", b"");
    assert_eq!(refs.status, 200);
    assert_eq!(refs.body, b"{}");
    assert_eq!(refs.content_type("/refs"), "application/json");

    let missing = omoplata_cli::sync::respond(hosted.path(), "GET", "/object/sha256:00", b"");
    assert_eq!(missing.status, 404);
    let unknown = omoplata_cli::sync::respond(hosted.path(), "DELETE", "/refs", b"");
    assert_eq!(unknown.status, 404);

    let bad_push = omoplata_cli::sync::respond(hosted.path(), "POST", "/push", b"not json");
    assert_eq!(bad_push.status, 200, "refusals travel as {{ok:false}}");
    let result: serde_json::Value = serde_json::from_slice(&bad_push.body).unwrap();
    assert_eq!(result["ok"], false);
}
