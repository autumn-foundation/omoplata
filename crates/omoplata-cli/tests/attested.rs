//! Attested approvals (ADR-0018): `omo key`, `omo reviewer`,
//! `omo approve --sign-key`, and `omo queue add --attested` on every landing
//! path (land, push authority, backport).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::tempdir;

fn omo() -> Command {
    let mut c = Command::cargo_bin("omo").unwrap();
    c.env_remove("OMO_SIGNING_KEY");
    c
}

const FOO: &str = "fn foo() -> i32 {\n    1\n}\n";

fn init(root: &Path) {
    omo().arg("init").arg(root).assert().success();
}

/// A pending submission `sub` by `author` over a workspace holding `FOO`.
/// Returns the workspace's working-copy directory.
fn pending_submission(root: &Path, sub: &str, author: &str) -> PathBuf {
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
    wc
}

/// Generate a key at `dir/<name>.key`; returns (path, public key).
fn keygen(dir: &Path, name: &str) -> (PathBuf, String) {
    let path = dir.join(format!("{name}.key"));
    let out = omo()
        .args(["key", "generate", "--out"])
        .arg(&path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let public = String::from_utf8(out).unwrap().trim().to_owned();
    assert!(public.starts_with("ed25519:"), "{public}");
    (path, public)
}

fn trust(root: &Path, name: &str, public: &str) {
    omo()
        .args(["reviewer", "add", name, public, "--repo"])
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "trusted {public} for reviewer {name}"
        )));
}

fn approve_signed(root: &Path, sub: &str, by: &str, key: &Path) -> assert_cmd::assert::Assert {
    omo()
        .args(["approve", sub, "--by", by, "--sign-key"])
        .arg(key)
        .arg("--repo")
        .arg(root)
        .assert()
}

fn approve(root: &Path, sub: &str, by: &str) {
    omo()
        .args(["approve", sub, "--by", by, "--repo"])
        .arg(root)
        .assert()
        .success();
}

fn attested_queue(root: &Path, extra: &[&str]) {
    omo()
        .args(["queue", "add", "release", "--attested"])
        .args(extra)
        .arg("--repo")
        .arg(root)
        .assert()
        .success()
        .stdout(predicate::str::contains("attested"));
}

fn land(root: &Path, sub: &str, queue: &str) -> assert_cmd::assert::Assert {
    omo()
        .args(["land", sub, "--queue", queue, "--repo"])
        .arg(root)
        .assert()
}

#[test]
fn key_generate_writes_a_private_file_and_show_matches() {
    let dir = tempdir().unwrap();
    let (path, public) = keygen(dir.path(), "alice");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("omoplata-ed25519-secret:"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }
    omo()
        .args(["key", "show"])
        .arg(&path)
        .assert()
        .success()
        .stdout(format!("{public}\n"));
    // No silent overwrite of an existing key.
    omo()
        .args(["key", "generate", "--out"])
        .arg(&path)
        .assert()
        .failure()
        .stderr(predicate::str::contains("could not create key file"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    let other = omo()
        .args(["key", "generate", "--force", "--out"])
        .arg(&path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_ne!(String::from_utf8(other).unwrap().trim(), public);
}

#[cfg(unix)]
#[test]
fn forced_overwrite_of_a_readable_file_makes_it_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempdir().unwrap();
    let path = dir.path().join("shared.key");
    std::fs::write(&path, "old").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    omo()
        .args(["key", "generate", "--force", "--out"])
        .arg(&path)
        .assert()
        .success();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");
}

#[test]
fn reviewer_keyring_add_list_remove() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    let (_, alice) = keygen(r, "alice");
    let (_, alice2) = keygen(r, "alice2");
    trust(r, "alice", &alice);
    trust(r, "alice", &alice2);
    omo()
        .args(["reviewer", "add", "alice", &alice, "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains("already trusted"));
    omo()
        .args(["reviewer", "add", "bob", &alice, "--repo"])
        .arg(r)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "already trusted for reviewer \"alice\"",
        ));
    omo()
        .args(["reviewer", "add", "bob", "ed25519:nothex", "--repo"])
        .arg(r)
        .assert()
        .failure()
        .stderr(predicate::str::contains("invalid reviewer key"));
    omo()
        .args(["reviewer", "list", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("alice  {alice}")))
        .stdout(predicate::str::contains(format!("alice  {alice2}")));
    omo()
        .args(["reviewer", "remove", "alice", &alice, "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains("removed 1 key for reviewer alice"));
    omo()
        .args(["reviewer", "remove", "alice", "--repo"])
        .arg(r)
        .assert()
        .success();
    omo()
        .args(["reviewer", "remove", "alice", "--repo"])
        .arg(r)
        .assert()
        .failure()
        .stderr(predicate::str::contains("no such trusted key"));
    omo()
        .args(["reviewer", "list", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout("");
}

#[test]
fn attested_queue_refuses_unsigned_and_untrusted_and_lands_trusted() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    attested_queue(r, &[]);
    pending_submission(r, "sub-1", "agent-1");

    approve(r, "sub-1", "alice");
    land(r, "sub-1", "release")
        .failure()
        .code(2)
        .stderr(predicate::str::contains(
            "it has 0 of 1 required approvals (1 approval is not attested by a trusted key)",
        ));

    // Signed, but the repository trusts nobody yet.
    let (key, public) = keygen(r, "alice");
    approve_signed(r, "sub-1", "alice", &key)
        .success()
        .stdout(predicate::str::contains("already approved sub-1"))
        .stdout(predicate::str::contains(format!(
            "attested by alice with {public}"
        )));
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains("not attested"));

    trust(r, "alice", &public);
    land(r, "sub-1", "release").success();
}

#[test]
fn key_trusted_for_someone_else_does_not_attest() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    attested_queue(r, &[]);
    pending_submission(r, "sub-1", "agent-1");
    let (mallory_key, mallory) = keygen(r, "mallory");
    trust(r, "mallory", &mallory);
    // mallory signs as alice with her own (trusted-for-mallory) key.
    approve_signed(r, "sub-1", "alice", &mallory_key).success();
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains("not attested"));
}

#[test]
fn editing_after_signing_makes_the_attestation_stale() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    attested_queue(r, &[]);
    let wc = pending_submission(r, "sub-1", "agent-1");
    let (key, public) = keygen(r, "alice");
    trust(r, "alice", &public);
    approve_signed(r, "sub-1", "alice", &key).success();

    // The workspace drifts after review; land snapshots it, so the content
    // landing is not the content alice signed.
    std::fs::write(wc.join("lib.rs"), "fn foo() -> i32 {\n    2\n}\n").unwrap();
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains("not attested"));

    // Re-signing the new content admits it.
    approve_signed(r, "sub-1", "alice", &key).success();
    land(r, "sub-1", "release").success();
}

#[test]
fn signing_key_env_var_and_named_reviewer() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    attested_queue(r, &["--min-approvals", "2", "--reviewer", "lead"]);
    pending_submission(r, "sub-1", "agent-1");
    let (alice_key, alice) = keygen(r, "alice");
    let (lead_key, lead) = keygen(r, "lead");
    trust(r, "alice", &alice);
    trust(r, "lead", &lead);
    approve_signed(r, "sub-1", "alice", &alice_key).success();
    approve(r, "sub-1", "lead");
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains("1 of 2 required approvals"));
    omo()
        .env("OMO_SIGNING_KEY", &lead_key)
        .args(["approve", "sub-1", "--by", "lead", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains("attested by lead"));
    land(r, "sub-1", "release").success();
}

#[test]
fn named_reviewer_unsigned_is_reported_as_needing_attestation() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    attested_queue(r, &["--reviewer", "lead"]);
    pending_submission(r, "sub-1", "agent-1");
    let (alice_key, alice) = keygen(r, "alice");
    trust(r, "alice", &alice);
    approve_signed(r, "sub-1", "alice", &alice_key).success();
    approve(r, "sub-1", "lead");
    land(r, "sub-1", "release")
        .failure()
        .stderr(predicate::str::contains(
            "it still needs attested approval from lead",
        ));
}

#[test]
fn attested_flag_conflicts_with_no_approval_and_lists() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    omo()
        .args(["queue", "add", "x", "--attested", "--no-approval", "--repo"])
        .arg(r)
        .assert()
        .failure();
    attested_queue(r, &[]);
    omo()
        .args(["queue", "list", "--repo"])
        .arg(r)
        .assert()
        .success()
        .stdout(predicate::str::contains("release  approval=1 attested"))
        .stdout(predicate::str::contains("trunk  approval=required"));
}

#[test]
fn unattested_queues_are_unchanged_by_signing() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    pending_submission(r, "sub-1", "agent-1");
    let (key, _) = keygen(r, "alice");
    approve_signed(r, "sub-1", "alice", &key)
        .success()
        .stdout(predicate::str::contains(
            "approved sub-1 (by alice; 1 approval: alice)",
        ));
    land(r, "sub-1", "trunk").success();
}

#[test]
fn bad_signing_key_file_is_refused_without_recording_approval() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    pending_submission(r, "sub-1", "agent-1");
    let bogus = r.join("bogus.key");
    std::fs::write(&bogus, "not a key").unwrap();
    approve_signed(r, "sub-1", "alice", &bogus)
        .failure()
        .stderr(predicate::str::contains("is not an omoplata signing key"));
    land(r, "sub-1", "trunk")
        .failure()
        .stderr(predicate::str::contains("is not approved"));
}

/// Authority `a` with an attested release queue that trusts alice's key;
/// client `b` with a pending submission and a remote `origin` -> `a`.
fn authority_and_client(a: &Path, b: &Path, alice_public: &str) {
    init(a);
    attested_queue(a, &[]);
    trust(a, "alice", alice_public);
    init(b);
    pending_submission(b, "sub-1", "agent-1");
    omo()
        .args(["remote", "add", "origin", a.to_str().unwrap(), "--repo"])
        .arg(b)
        .assert()
        .success();
}

fn push(b: &Path) -> assert_cmd::assert::Assert {
    omo()
        .args(["push", "origin", "sub-1", "--queue", "release", "--repo"])
        .arg(b)
        .assert()
}

#[test]
fn push_authority_verifies_against_its_own_keyring() {
    let keys = tempdir().unwrap();
    let (alice_key, alice) = keygen(keys.path(), "alice");
    let (mallory_key, mallory) = keygen(keys.path(), "mallory");
    let (da, db) = (tempdir().unwrap(), tempdir().unwrap());
    let (a, b) = (da.path(), db.path());
    authority_and_client(a, b, &alice);

    // A bare name claim is not enough at the authority.
    approve(b, "sub-1", "alice");
    push(b)
        .failure()
        .stderr(predicate::str::contains("not attested"));

    // The client trusting mallory's key as alice changes nothing: the client's
    // keyring is not the authority's.
    trust(b, "alice", &mallory);
    approve_signed(b, "sub-1", "alice", &mallory_key).success();
    push(b)
        .failure()
        .stderr(predicate::str::contains("not attested"));

    approve_signed(b, "sub-1", "alice", &alice_key).success();
    push(b).success();
    // The authority's keyring was not replaced by the client's.
    omo()
        .args(["reviewer", "list", "--repo"])
        .arg(a)
        .assert()
        .success()
        .stdout(format!("alice  {alice}\n"));
}

#[test]
fn backport_into_attested_queue_needs_a_signature() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    attested_queue(r, &[]);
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
        .stderr(predicate::str::contains("not attested"));
    let (key, public) = keygen(r, "alice");
    trust(r, "alice", &public);
    approve_signed(r, "sub-1", "alice", &key).success();
    backport().success();
}

/// A push may only move its own changes' refs: a crafted payload that also
/// carries a `reconciled/<queue>` tip (or a duplicate tip) is refused before
/// any ref moves, so unreviewed content can't ride along with a valid
/// approval.
#[test]
fn push_payload_with_foreign_tips_is_refused() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    init(r);
    let refs_before = omoplata_cli::sync::respond(r, "GET", "/refs", b"").body;
    let tip = "sha256:".to_owned() + &"ab".repeat(32);
    for tips in [
        serde_json::json!([["c1", tip], ["reconciled/trunk", tip]]),
        serde_json::json!([["c1", tip], ["c1", tip]]),
    ] {
        let payload = serde_json::json!({
            "queue": "trunk",
            "submission": {
                "id": "sub-1", "title": "t", "changes": ["c1"], "author": "a",
                "approval": {"Approved": {"reviewer": "alice", "certificates": []}}
            },
            "tips": tips,
            "objects": [],
        });
        let reply =
            omoplata_cli::sync::respond(r, "POST", "/push", &serde_json::to_vec(&payload).unwrap());
        let result: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(result["ok"], false, "{result}");
        assert!(
            result["message"].as_str().unwrap().contains("push refused"),
            "{result}"
        );
    }
    let refs_after = omoplata_cli::sync::respond(r, "GET", "/refs", b"").body;
    assert_eq!(refs_before, refs_after);
}
