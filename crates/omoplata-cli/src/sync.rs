//! Networked transport for omoplata remotes (ADR-0010, Phase: networked reach).
//!
//! A minimal, dependency-free HTTP/1.1 client and server over [`std::net`],
//! plus the omoplata sync protocol. This is the local-path transport lifted onto
//! a socket: `omo serve` exposes a repository as a **landing authority** off-box,
//! and `omo fetch` / `omo push` speak to it over `http://`.
//!
//! Scope: HTTP only, no TLS — TLS is terminated by a fronting proxy/tunnel
//! (see ADR-0010), not built in. Authentication is an optional bearer token:
//! `omo serve --token <t>` requires `Authorization: Bearer <t>` on every request
//! and answers `401` otherwise; an open server (no token) accepts all comers, for
//! loopback / trusted networks.
//!
//! Protocol (all bodies are UTF-8):
//! * `GET /refs` → JSON `{ "<ref>": "<commit>", … }` — the queue-visible refs
//!   (`public/*` and `reconciled/*`).
//! * `GET /object/<id>` → the object's canonical bytes (octet-stream), or 404.
//! * `POST /push` → a [`PushPayload`] JSON; the server writes the objects,
//!   records the change tips, and lands the submission through *its* policy,
//!   returning a [`PushResult`].
//! * `POST /enqueue` → a [`PushPayload`] JSON; the server writes the objects,
//!   records the change tips and the submission, and puts it in *its* landing
//!   queue for its runner (ADR-0026), returning a [`PushResult`]. An older
//!   server answers 404, so a client never mistakes a landing for an enqueue.
//! * `GET /queue` → JSON `{ "pending": [...], "processed": [...] }`, the
//!   server's landing queue (ADR-0020) as `omo queue pending --json` prints it.
//! * `POST /dequeue` → a [`DequeuePayload`] JSON; withdraws a waiting entry,
//!   returning a [`PushResult`].

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;

use anyhow::{anyhow, Context};
use serde::{Deserialize, Serialize};

use omoplata_store::{Object, ObjectId, Repository};
use omoplata_work::OpLog;

/// A parsed HTTP response.
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// If `remote` is a networked remote URL, return its base URL; else `None`
/// (the caller falls back to the local-path transport).
///
/// `http://host:port` (an `omo serve` daemon) and `https://host[:port]/path`
/// (a forge hosting the repository under a path, ADR-0017) are both accepted.
/// The base keeps any path and drops a trailing `/`, so protocol paths are
/// appended to it: `https://forge/omo/acme/app` + `/refs`.
#[must_use]
pub fn remote_base(remote: &str) -> Option<String> {
    let rest = remote
        .strip_prefix("http://")
        .or_else(|| remote.strip_prefix("https://"))?;
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.is_empty() || rest.contains(['?', '#', ' ']) {
        return None;
    }
    Some(remote.trim_end_matches('/').to_owned())
}

/// `GET path` against the remote at `base`, optionally bearer-authenticated.
pub fn get(base: &str, path: &str, token: Option<&str>) -> anyhow::Result<HttpResponse> {
    request(base, "GET", path, &[], token)
}

/// `POST path` with `body` against the remote at `base`, optionally
/// bearer-authenticated.
pub fn post(
    base: &str,
    path: &str,
    body: &[u8],
    token: Option<&str>,
) -> anyhow::Result<HttpResponse> {
    request(base, "POST", path, body, token)
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        // Statuses are protocol answers (404 = no such object), not errors.
        .http_status_as_error(false)
        .build()
        .new_agent()
}

fn request(
    base: &str,
    method: &str,
    path: &str,
    body: &[u8],
    token: Option<&str>,
) -> anyhow::Result<HttpResponse> {
    let url = format!("{base}{path}");
    let agent = agent();
    let auth = token.map(|t| format!("Bearer {t}"));
    let response = if method == "POST" {
        let mut req = agent.post(&url).header("Content-Type", "application/json");
        if let Some(auth) = &auth {
            req = req.header("Authorization", auth);
        }
        req.send(body)
    } else {
        let mut req = agent.get(&url);
        if let Some(auth) = &auth {
            req = req.header("Authorization", auth);
        }
        req.call()
    }
    .with_context(|| format!("{method} {url}"))?;
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_vec()
        .with_context(|| format!("reading {method} {url} response"))?;
    Ok(HttpResponse { status, body })
}

/// Largest response body the client accepts (objects and ref lists).
const MAX_RESPONSE_BYTES: u64 = 512 * 1024 * 1024;

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

// --- protocol payloads -------------------------------------------------------

/// The body of a `POST /push`: a submission to land on the server's queue, the
/// change tips it references, and the object closure the server may be missing.
#[derive(Debug, Serialize, Deserialize)]
pub struct PushPayload {
    /// Target queue on the server (default `trunk`).
    pub queue: String,
    /// The submission (its approval and certificates travel with it).
    pub submission: omoplata_identity::Submission,
    /// `(change id, tip commit)` for each change the submission references.
    pub tips: Vec<(String, String)>,
    /// `(object id, hex-encoded canonical bytes)` for the pushed closure.
    pub objects: Vec<(String, String)>,
}

/// The body of a `POST /dequeue`: withdraw a waiting submission (ADR-0026).
#[derive(Debug, Serialize, Deserialize)]
pub struct DequeuePayload {
    /// The submission to withdraw.
    pub submission: String,
    /// The queue it waits in.
    pub queue: String,
}

/// The result of a `POST /push`, `/enqueue` or `/dequeue`.
#[derive(Debug, Serialize, Deserialize)]
pub struct PushResult {
    pub ok: bool,
    pub message: String,
}

// --- client operations -------------------------------------------------------

/// Fetch the server's queue-visible refs (`name -> commit`).
pub fn fetch_refs(
    base: &str,
    token: Option<&str>,
) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let resp = get(base, "/refs", token)?;
    if resp.status != 200 {
        anyhow::bail!("remote {base}: GET /refs returned {}", resp.status);
    }
    serde_json::from_slice(&resp.body).context("decoding /refs response")
}

/// Fetch one object's canonical bytes by id.
pub fn fetch_object(base: &str, id: &str, token: Option<&str>) -> anyhow::Result<Vec<u8>> {
    let resp = get(base, &format!("/object/{id}"), token)?;
    if resp.status != 200 {
        anyhow::bail!("remote {base}: GET /object/{id} returned {}", resp.status);
    }
    Ok(resp.body)
}

/// Push a payload; returns the server's result (its land message, or an error).
pub fn push(base: &str, payload: &PushPayload, token: Option<&str>) -> anyhow::Result<PushResult> {
    post_json(base, "/push", payload, token)
}

/// Push a payload for the server to queue rather than land (ADR-0026);
/// returns the server's result (where it queued it, or an error).
pub fn enqueue(
    base: &str,
    payload: &PushPayload,
    token: Option<&str>,
) -> anyhow::Result<PushResult> {
    post_json(base, "/enqueue", payload, token)
}

/// Withdraw a waiting submission from the server's landing queue.
pub fn dequeue(
    base: &str,
    payload: &DequeuePayload,
    token: Option<&str>,
) -> anyhow::Result<PushResult> {
    post_json(base, "/dequeue", payload, token)
}

/// Fetch the server's landing queue (`{pending, processed}`).
pub fn fetch_queue(base: &str, token: Option<&str>) -> anyhow::Result<omoplata_work::LandingQueue> {
    let resp = get(base, "/queue", token)?;
    if resp.status == 404 {
        anyhow::bail!("remote {base} does not serve its landing queue (it predates ADR-0026)");
    }
    if resp.status != 200 {
        anyhow::bail!("remote {base}: GET /queue returned {}", resp.status);
    }
    serde_json::from_slice(&resp.body).context("decoding /queue response")
}

/// POST `payload` as JSON to `path` and decode the server's [`PushResult`].
fn post_json<T: Serialize>(
    base: &str,
    path: &str,
    payload: &T,
    token: Option<&str>,
) -> anyhow::Result<PushResult> {
    let body = serde_json::to_vec(payload)?;
    let resp = post(base, path, &body, token)?;
    // The server encodes application-level refusals as `{ok:false}` with 200;
    // a non-200 is a transport/parse failure.
    if resp.status == 404 && path != "/push" {
        anyhow::bail!(
            "remote {base} does not support POST {path}: it predates queued pushes \
             (ADR-0026); upgrade it, or push without --enqueue to land synchronously"
        );
    }
    if resp.status != 200 {
        anyhow::bail!(
            "remote {base}: POST {path} returned {} ({})",
            resp.status,
            String::from_utf8_lossy(&resp.body).trim()
        );
    }
    serde_json::from_slice(&resp.body).with_context(|| format!("decoding {path} response"))
}

// --- server ------------------------------------------------------------------

/// Serve `repo_path` over HTTP at `addr` until interrupted. Prints the bound
/// address (useful when `addr` ends in `:0`). One thread per connection; writes
/// serialize on the repository's advisory lock, so concurrent pushes are safe.
///
/// If `token` is `Some`, every request must carry `Authorization: Bearer <token>`
/// or it is answered `401`; `None` serves openly (loopback / trusted network).
pub fn serve(repo_path: PathBuf, addr: &str, token: Option<String>) -> anyhow::Result<()> {
    let listener = TcpListener::bind(addr).with_context(|| format!("binding {addr}"))?;
    let bound = listener.local_addr()?;
    let auth = if token.is_some() {
        " (authenticated)"
    } else {
        ""
    };
    println!("omo serve: {} on http://{bound}{auth}", repo_path.display());
    // Flush so a parent process reading stdout sees the address immediately.
    std::io::stdout().flush().ok();

    let token = std::sync::Arc::new(token);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let repo_path = repo_path.clone();
                let token = std::sync::Arc::clone(&token);
                std::thread::spawn(move || {
                    if let Err(e) = handle(&stream, &repo_path, token.as_deref()) {
                        let _ = write_response(&stream, 500, b"", &e.to_string());
                    }
                });
            }
            Err(e) => eprintln!("omo serve: accept error: {e}"),
        }
    }
    Ok(())
}

fn handle(
    stream: &TcpStream,
    repo_path: &std::path::Path,
    token: Option<&str>,
) -> anyhow::Result<()> {
    let (method, path, bearer, body) = read_request(stream)?;
    // Bearer-token gate: when the server was started with a token, every request
    // must present it. Unauthenticated servers (`token == None`) skip the check.
    if let Some(expected) = token {
        if bearer.as_deref() != Some(expected) {
            return write_response(stream, 401, b"", "Unauthorized");
        }
    }
    let reply = respond(repo_path, &method, &path, &body);
    write_response(stream, reply.status, &reply.body, reply.reason())
}

/// A protocol reply: an HTTP status and body, independent of any socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// HTTP status code.
    pub status: u16,
    /// Response body (JSON for `/refs` and `/push`, object bytes for
    /// `/object/<id>`, empty or an error message otherwise).
    pub body: Vec<u8>,
}

impl Reply {
    fn new(status: u16, body: Vec<u8>) -> Self {
        Self { status, body }
    }

    /// The reason phrase for [`Reply::status`].
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self.status {
            200 => "OK",
            401 => "Unauthorized",
            404 => "Not Found",
            _ => "Error",
        }
    }

    /// The `Content-Type` a server should send with this reply.
    #[must_use]
    pub fn content_type(&self, path: &str) -> &'static str {
        if self.status == 200 && path.starts_with("/object/") {
            "application/octet-stream"
        } else if self.status == 200 {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        }
    }
}

/// Answer one sync-protocol request against the repository at `repo_path`.
///
/// This is the whole landing authority minus the socket and authentication:
/// `omo serve` calls it after its bearer-token check, and a forge that hosts
/// omoplata repositories calls it after its own access checks, with `path`
/// relative to wherever it mounts the repository (`/refs`, `/object/<id>`,
/// `/push`). A push lands through the repository's own queue policy under its
/// lock, exactly as `omo push` to `omo serve` does.
#[must_use]
pub fn respond(repo_path: &std::path::Path, method: &str, path: &str, body: &[u8]) -> Reply {
    match (method, path) {
        ("GET", "/refs") => match serve_refs(repo_path)
            .and_then(|refs| serde_json::to_vec(&refs).context("encoding refs"))
        {
            Ok(body) => Reply::new(200, body),
            Err(e) => Reply::new(500, e.to_string().into_bytes()),
        },
        ("GET", p) if p.starts_with("/object/") => {
            let id = &p["/object/".len()..];
            match serve_object(repo_path, id)
                .inspect_err(|e| crate::stats::record_error(repo_path, e))
            {
                Ok(Some(bytes)) => Reply::new(200, bytes),
                Ok(None) => Reply::new(404, Vec::new()),
                Err(e) => Reply::new(500, e.to_string().into_bytes()),
            }
        }
        ("POST", "/push") => push_reply(
            serde_json::from_slice::<PushPayload>(body)
                .context("decoding push payload")
                .and_then(|payload| crate::accept_push(repo_path, payload))
                .inspect_err(|e| crate::stats::record_error(repo_path, e)),
        ),
        ("POST", "/enqueue") => push_reply(
            serde_json::from_slice::<PushPayload>(body)
                .context("decoding enqueue payload")
                .and_then(|payload| crate::accept_enqueue(repo_path, payload))
                .inspect_err(|e| crate::stats::record_error(repo_path, e)),
        ),
        ("POST", "/dequeue") => push_reply(
            serde_json::from_slice::<DequeuePayload>(body)
                .context("decoding dequeue payload")
                .and_then(|payload| crate::landq::withdraw(repo_path, &payload)),
        ),
        ("GET", "/queue") => match Repository::open(repo_path)
            .map_err(anyhow::Error::from)
            .and_then(|repo| {
                omoplata_work::LandingQueue::load(omoplata_work::LandingQueue::path_in(&repo))
                    .map_err(anyhow::Error::from)
            })
            .and_then(|lq| serde_json::to_vec(&lq).context("encoding queue"))
        {
            Ok(body) => Reply::new(200, body),
            Err(e) => Reply::new(500, e.to_string().into_bytes()),
        },
        _ => Reply::new(404, Vec::new()),
    }
}

/// Encode an application-level outcome as a `200` [`PushResult`] reply.
fn push_reply(outcome: anyhow::Result<String>) -> Reply {
    let result = match outcome {
        Ok(message) => PushResult { ok: true, message },
        Err(e) => PushResult {
            ok: false,
            message: e.to_string(),
        },
    };
    match serde_json::to_vec(&result) {
        Ok(body) => Reply::new(200, body),
        Err(e) => Reply::new(500, e.to_string().into_bytes()),
    }
}

/// The queue-visible refs a client may fetch: landed (`public/*`) and the
/// merged-trunk heads (`reconciled/*`). Private `ws/*` tips are never served.
fn serve_refs(
    repo_path: &std::path::Path,
) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let repo = Repository::open(repo_path)?;
    let refs = OpLog::load(crate::oplog_path(&repo))?.refs_now();
    Ok(refs
        .into_iter()
        .filter(|(k, _)| k.starts_with("public/") || k.starts_with("reconciled/"))
        .map(|(k, v)| (k, v.to_string()))
        .collect())
}

/// The canonical bytes of an object, or `None` if the store does not have it.
fn serve_object(repo_path: &std::path::Path, id: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let repo = Repository::open(repo_path)?;
    let Ok(oid) = id.parse::<ObjectId>() else {
        return Ok(None);
    };
    if !repo.has_object(&oid) {
        return Ok(None);
    }
    Ok(Some(repo.read_object(&oid)?.serialize()))
}

/// Parse a request into `(method, path, bearer-token, body)`. The bearer token
/// is the value after `Authorization: Bearer `, if that header is present.
fn read_request(
    mut stream: &TcpStream,
) -> anyhow::Result<(String, String, Option<String>, Vec<u8>)> {
    // Read until the header terminator, then the Content-Length body.
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(anyhow!("connection closed before headers completed"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = std::str::from_utf8(&buf[..header_end]).context("non-utf8 request head")?;
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();

    let mut content_length = 0usize;
    let mut bearer = None;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let k = k.trim();
        if k.eq_ignore_ascii_case("content-length") {
            content_length = v.trim().parse().unwrap_or(0);
        } else if k.eq_ignore_ascii_case("authorization") {
            bearer = v
                .trim()
                .strip_prefix("Bearer ")
                .map(|t| t.trim().to_owned());
        }
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Ok((method, path, bearer, body))
}

fn write_response(
    mut stream: &TcpStream,
    status: u16,
    body: &[u8],
    reason: &str,
) -> anyhow::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

// --- hex (dependency-free object framing over JSON) --------------------------

/// Lower-case hex encoding of `bytes`.
#[must_use]
pub fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        out.push(char::from_digit((b & 0xf) as u32, 16).unwrap());
    }
    out
}

/// Decode a lower/upper-case hex string into bytes.
pub fn from_hex(s: &str) -> anyhow::Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        anyhow::bail!("odd-length hex string");
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow!("invalid hex digit"))?;
        let lo = (bytes[i + 1] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow!("invalid hex digit"))?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Ok(out)
}

/// Parse `(id, hex)` back into an [`Object`] (the id is re-derived on write, so
/// content-addressing self-verifies).
pub fn object_from_hex(hex: &str) -> anyhow::Result<Object> {
    let bytes = from_hex(hex)?;
    Object::deserialize(&bytes).map_err(|e| anyhow!("decoding object: {e}"))
}

#[cfg(test)]
mod remote_base_tests {
    use super::remote_base;

    #[test]
    fn accepts_http_daemons_and_https_forge_paths() {
        assert_eq!(
            remote_base("http://127.0.0.1:9000").as_deref(),
            Some("http://127.0.0.1:9000")
        );
        assert_eq!(
            remote_base("https://forge.example/omo/acme/app/").as_deref(),
            Some("https://forge.example/omo/acme/app")
        );
        assert_eq!(
            remote_base("https://forge.example:8443/omo/a/b").as_deref(),
            Some("https://forge.example:8443/omo/a/b")
        );
    }

    #[test]
    fn rejects_paths_and_malformed_urls() {
        assert_eq!(remote_base("../peer"), None);
        assert_eq!(remote_base("/srv/repo"), None);
        assert_eq!(remote_base("ftp://host/x"), None);
        assert_eq!(remote_base("https://"), None);
        assert_eq!(remote_base("https:///path"), None);
        assert_eq!(remote_base("https://host/x?token=1"), None);
    }
}
