//! A `receive-pack` **push** client over git's *local* transport (ADR-0005).
//!
//! The fetch half ([`crate::fetch_local`]) reads objects over the wire; this
//! module writes them. Like fetch, it spawns the server side of the protocol —
//! here `git receive-pack <dir>` — and speaks pkt-line over the child's stdio,
//! which is exactly what git's own local transport does for `file://` URLs and
//! plain paths. Networked transports would drive the same code over a socket.
//!
//! ## The exchange (protocol v0)
//! 1. Spawn `git receive-pack <dir>`.
//! 2. Read the **ref advertisement**: the remote's refs and capabilities. An
//!    empty repository advertises only the `capabilities^{}` placeholder.
//! 3. Decide every requested update locally ([`decide_update`]): a branch moves
//!    only by fast-forward unless forced, an existing tag is never moved unless
//!    forced, and an update that changes nothing is not sent.
//! 4. Send one `<old> <new> <ref>` command per accepted update (capabilities
//!    after a NUL on the first), then a flush-pkt.
//! 5. Unless every command is a delete, send a **packfile** holding exactly the
//!    objects reachable from the new tips and not from anything the remote
//!    already has ([`objects_to_send`]), written whole by
//!    [`crate::write_pack`].
//! 6. Read the **report-status**: `unpack ok` and one `ok <ref>` /
//!    `ng <ref> <reason>` line per command.
//!
//! `side-band` is never requested, so the report arrives as plain pkt-lines.
//!
//! The decision rule and the "the remote ends up with every object its refs
//! name" property are modeled and proven in `verus/omoplata_push_model.rs`
//! (P1–P4). No `unwrap`/`expect`/`panic` appears outside tests.

use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Write};

use crate::error::GitError;
use crate::native::{is_ancestor, GitObjectSource};
use crate::object::{GitObject, GitOid};
use crate::pack::write_pack;
use crate::wire::fetch::{read_advertisement_with_shallow, resolve_local_path, spawn_service};
use crate::wire::pkt::{read_pkt_line, trim_trailing_newline, write_flush, write_pkt_line};

/// The all-zero oid git uses for "no such ref" in an update command.
const ZERO_HEX: &str = "0000000000000000000000000000000000000000";

/// The tree-entry mode of a gitlink (a submodule commit). Its oid names an
/// object in *another* repository, so it is never sent.
const GITLINK_MODE: &str = "160000";

/// One ref update a caller asks for: point `dst` at `new` (or delete it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    /// The remote ref to update, a full name such as `refs/heads/main`.
    pub dst: String,
    /// The object to point it at, or `None` to delete the ref.
    pub new: Option<GitOid>,
    /// Allow a non-fast-forward branch update or moving an existing tag.
    pub force: bool,
}

/// What [`decide_update`] decided for one ref, before anything is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Send the update command.
    Send,
    /// The remote ref already holds the requested value; nothing to send.
    UpToDate,
    /// Refused locally; the remote is not asked.
    Reject(Rejection),
}

/// Why an update was refused (locally, or by the remote).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The remote branch is not an ancestor of the new value: pushing would
    /// discard remote commits. Fetch and merge first, or force.
    NonFastForward,
    /// The remote tag already exists and points elsewhere; tags are not moved
    /// without force.
    TagExists,
    /// A delete was asked for a ref the remote does not have.
    NoSuchRef,
    /// The remote does not advertise `delete-refs`.
    DeleteUnsupported,
    /// The remote refused the command (`ng <ref> <reason>`).
    Remote(String),
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonFastForward => f.write_str("non-fast-forward (fetch first, or force)"),
            Self::TagExists => f.write_str("tag already exists (force to move it)"),
            Self::NoSuchRef => f.write_str("remote ref does not exist"),
            Self::DeleteUnsupported => f.write_str("remote does not support deleting refs"),
            Self::Remote(reason) => write!(f, "remote rejected: {reason}"),
        }
    }
}

/// The outcome of one ref after a push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefStatus {
    /// The remote applied the update.
    Updated,
    /// Nothing to do: the remote already had the value.
    UpToDate,
    /// The update was refused.
    Rejected(Rejection),
}

/// The per-ref result of [`push_local`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefResult {
    /// The remote ref.
    pub dst: String,
    /// Its value before the push, as advertised (`None`: it did not exist).
    pub old: Option<GitOid>,
    /// The requested value (`None`: delete).
    pub new: Option<GitOid>,
    /// What happened.
    pub status: RefStatus,
}

/// The result of [`push_local`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WirePush {
    /// One entry per requested update, in request order.
    pub refs: Vec<RefResult>,
    /// Objects written into the packfile.
    pub objects: usize,
    /// Packfile size in bytes (0 when no pack was sent).
    pub pack_bytes: usize,
}

impl WirePush {
    /// Whether any requested update was refused, locally or by the remote.
    #[must_use]
    pub fn any_rejected(&self) -> bool {
        self.refs
            .iter()
            .any(|r| matches!(r.status, RefStatus::Rejected(_)))
    }
}

/// Decide one ref update from the remote's current value `old`, the requested
/// value `new`, and whether `old` is an ancestor of `new` in the pushing repo.
///
/// The rule (Verus P1, P2 in `verus/omoplata_push_model.rs`):
/// - deleting needs the ref to exist;
/// - otherwise `old == new` is up to date and is not sent;
/// - creating a ref is always allowed;
/// - an existing `refs/tags/…` ref moves only with `force`;
/// - any other existing ref moves only when `old` is an ancestor of `new`
///   (a fast-forward), or with `force`.
#[must_use]
pub fn decide_update(
    dst: &str,
    old: Option<GitOid>,
    new: Option<GitOid>,
    force: bool,
    fast_forward: bool,
) -> Decision {
    match (old, new) {
        (None, None) => Decision::Reject(Rejection::NoSuchRef),
        _ if old == new => Decision::UpToDate,
        (Some(_), None) | (None, Some(_)) => Decision::Send,
        (Some(_), Some(_)) if force => Decision::Send,
        (Some(_), Some(_)) if dst.starts_with("refs/tags/") => {
            Decision::Reject(Rejection::TagExists)
        }
        (Some(_), Some(_)) if fast_forward => Decision::Send,
        (Some(_), Some(_)) => Decision::Reject(Rejection::NonFastForward),
    }
}

/// The objects a push must send: everything reachable from `tips` (following
/// tag targets, commit parents and trees, and tree entries) that is not
/// reachable from `haves`, in the order they were discovered.
///
/// `haves` are commits the remote already holds; the walk from them stops
/// quietly at anything the local repository lacks (a local shallow boundary),
/// and does not follow the parents of `remote_shallow` commits, which a
/// shallow remote advertises because it lacks their parents. Either way the
/// excluded set only shrinks, so nothing the remote needs is left out.
/// Gitlink (submodule) entries are skipped.
///
/// # Errors
/// [`GitError::MissingObject`] if an object reachable from `tips` is not in
/// `src` (the remote could not be left connected), or a read error.
pub fn objects_to_send(
    src: &mut GitObjectSource,
    tips: &[GitOid],
    haves: &[GitOid],
    remote_shallow: &HashSet<GitOid>,
) -> Result<Vec<(GitOid, GitObject)>, GitError> {
    let mut excluded: HashSet<GitOid> = HashSet::new();
    walk(
        src,
        haves,
        &mut excluded,
        &mut |_, _| Ok(()),
        remote_shallow,
        false,
    )?;
    let mut out = Vec::new();
    let mut seen = excluded;
    walk(
        src,
        tips,
        &mut seen,
        &mut |oid, object| {
            out.push((oid, object.clone()));
            Ok(())
        },
        &HashSet::new(),
        true,
    )?;
    Ok(out)
}

/// Depth-first walk of the object graph from `starts`, skipping (and adding
/// to) `seen`, calling `visit` on each new object. The parents of a commit in
/// `cut` are not followed. With `strict`, a missing object is an error;
/// otherwise it ends that path.
fn walk(
    src: &mut GitObjectSource,
    starts: &[GitOid],
    seen: &mut HashSet<GitOid>,
    visit: &mut dyn FnMut(GitOid, &GitObject) -> Result<(), GitError>,
    cut: &HashSet<GitOid>,
    strict: bool,
) -> Result<(), GitError> {
    let mut stack: Vec<GitOid> = starts.iter().rev().copied().collect();
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let Some(object) = src.get(oid)? else {
            if strict {
                return Err(GitError::MissingObject(oid.hex()));
            }
            continue;
        };
        visit(oid, &object)?;
        match &object {
            GitObject::Blob(_) => {}
            GitObject::Tree(entries) => {
                for entry in entries.iter().rev() {
                    if entry.mode != GITLINK_MODE {
                        stack.push(GitOid::from_bytes(entry.oid));
                    }
                }
            }
            GitObject::Commit(commit) => {
                if !cut.contains(&oid) {
                    for parent in commit.parents.iter().rev() {
                        stack.push(*parent);
                    }
                }
                stack.push(commit.tree);
            }
            GitObject::Tag(tag) => stack.push(tag.object),
        }
    }
    Ok(())
}

/// Push `updates` from the git repository behind `src` to the local git
/// repository at `url_or_path`, over `git receive-pack`.
///
/// Every update is decided locally first ([`decide_update`]); only accepted
/// updates are sent, and they are sent together, as `git push` does without
/// `--atomic`. A rejected update is reported, not an error: check
/// [`WirePush::any_rejected`].
///
/// # Errors
/// [`GitError::Wire`] if `git receive-pack` cannot be spawned or exits
/// non-zero, [`GitError::BadRef`] if two updates name the same ref,
/// [`GitError::WireProto`] on a malformed advertisement or report,
/// [`GitError::MissingObject`] if `src` lacks an object the new tips reach,
/// or a pack-writing or read error. If the remote reports that it could not
/// unpack the pack, that is a [`GitError::Wire`] error and no ref moved.
pub fn push_local(
    url_or_path: &str,
    src: &mut GitObjectSource,
    updates: &[RefUpdate],
) -> Result<WirePush, GitError> {
    // Two updates of one ref cannot both be applied, and the remote would
    // report them under one name. Refuse before anything is spawned, as git
    // does ("multiple updates for ref … not allowed").
    let mut dsts = HashSet::new();
    if let Some(dup) = updates.iter().find(|u| !dsts.insert(u.dst.as_str())) {
        return Err(GitError::BadRef {
            name: dup.dst.clone(),
            reason: "more than one update for this ref in one push",
        });
    }
    let dir = resolve_local_path(url_or_path);
    let mut child = spawn_service("receive-pack", &dir)?;
    match push_session(&mut child, src, updates) {
        Ok(pushed) => {
            reap(child)?;
            Ok(pushed)
        }
        Err(e) => {
            // Never leave a zombie: stop the server and reap it, whatever failed.
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

/// The conversation with a spawned `receive-pack`, up to (not including)
/// reaping it. Its stdin is dropped on return, so the server sees EOF.
fn push_session(
    child: &mut std::process::Child,
    src: &mut GitObjectSource,
    updates: &[RefUpdate],
) -> Result<WirePush, GitError> {
    let mut stdin = child.stdin.take().ok_or(GitError::Wire(
        "receive-pack stdin was not piped".to_owned(),
    ))?;
    let stdout = child.stdout.take().ok_or(GitError::Wire(
        "receive-pack stdout was not piped".to_owned(),
    ))?;
    let mut reader = BufReader::new(stdout);

    let (advertised, server_caps, remote_shallow) = read_advertisement_with_shallow(&mut reader)?;
    let mut remote: HashMap<String, GitOid> = HashMap::new();
    let mut have_oids: Vec<GitOid> = Vec::new();
    for (name, oid) in advertised {
        have_oids.push(oid);
        // `.have` lines name objects in alternates, not refs.
        if name != ".have" {
            remote.insert(name, oid);
        }
    }

    // Decide every update locally.
    let mut refs: Vec<RefResult> = Vec::with_capacity(updates.len());
    for update in updates {
        let old = remote.get(&update.dst).copied();
        let fast_forward = match (old, update.new) {
            (Some(o), Some(n)) => is_ancestor(src, o, n)?,
            _ => false,
        };
        let mut decision = decide_update(&update.dst, old, update.new, update.force, fast_forward);
        if decision == Decision::Send
            && update.new.is_none()
            && !server_caps.contains("delete-refs")
        {
            decision = Decision::Reject(Rejection::DeleteUnsupported);
        }
        let status = match decision {
            // Provisionally "updated"; the report-status below confirms it.
            Decision::Send => RefStatus::Updated,
            Decision::UpToDate => RefStatus::UpToDate,
            Decision::Reject(why) => RefStatus::Rejected(why),
        };
        refs.push(RefResult {
            dst: update.dst.clone(),
            old,
            new: update.new,
            status,
        });
    }
    let sending: Vec<usize> = (0..refs.len())
        .filter(|&i| refs[i].status == RefStatus::Updated)
        .collect();

    if sending.is_empty() {
        // No commands: a lone flush-pkt ends the session cleanly.
        write_flush(&mut stdin)?;
        drop(stdin);
        return Ok(WirePush {
            refs,
            objects: 0,
            pack_bytes: 0,
        });
    }

    // Build the pack before saying anything: if the source lacks an object the
    // new tips reach, nothing is sent and no remote ref can move. The pack is
    // what the new tips reach that the remote does not already have.
    let tips: Vec<GitOid> = sending.iter().filter_map(|&i| refs[i].new).collect();
    let (pack, objects) = if tips.is_empty() {
        (None, 0)
    } else {
        let send = objects_to_send(src, &tips, &have_oids, &remote_shallow)?;
        let objects: Vec<GitObject> = send.into_iter().map(|(_, o)| o).collect();
        (Some(write_pack(&objects)?), objects.len())
    };
    let pack_bytes = pack.as_ref().map_or(0, Vec::len);

    // Commands, capabilities after a NUL on the first.
    let caps = requested_capabilities(&server_caps);
    for (n, &i) in sending.iter().enumerate() {
        let r = &refs[i];
        let mut line = format!("{} {} {}", hex_or_zero(r.old), hex_or_zero(r.new), r.dst);
        if n == 0 && !caps.is_empty() {
            line.push('\0');
            line.push_str(&caps.join(" "));
        }
        line.push('\n');
        write_pkt_line(&mut stdin, line.as_bytes())?;
    }
    write_flush(&mut stdin)?;

    if let Some(pack) = &pack {
        stdin
            .write_all(pack)
            .map_err(|e| GitError::Wire(format!("sending packfile: {e}")))?;
    }
    stdin
        .flush()
        .map_err(|e| GitError::Wire(format!("flushing push: {e}")))?;
    drop(stdin);

    if caps.contains(&"report-status") {
        let report = read_report(&mut reader)?;
        for &i in &sending {
            match report.get(&refs[i].dst) {
                Some(Ok(())) => {}
                Some(Err(reason)) => {
                    refs[i].status = RefStatus::Rejected(Rejection::Remote(reason.clone()));
                }
                None => {
                    refs[i].status =
                        RefStatus::Rejected(Rejection::Remote("no status reported".to_owned()));
                }
            }
        }
    } else {
        // Without report-status the only signal is the exit status.
        let mut rest = Vec::new();
        reader
            .read_to_end(&mut rest)
            .map_err(|e| GitError::Wire(e.to_string()))?;
    }
    Ok(WirePush {
        refs,
        objects,
        pack_bytes,
    })
}

/// The capabilities to ask `receive-pack` for: `report-status` (per-ref
/// results) and `delete-refs` when offered, and `agent`. Never `side-band`,
/// so the report arrives as plain pkt-lines.
fn requested_capabilities(server_caps: &HashSet<String>) -> Vec<&'static str> {
    let mut caps = Vec::new();
    for cap in ["report-status", "delete-refs"] {
        if server_caps.contains(cap) {
            caps.push(cap);
        }
    }
    caps.push("agent=omoplata");
    caps
}

fn hex_or_zero(oid: Option<GitOid>) -> String {
    oid.map_or_else(|| ZERO_HEX.to_owned(), |o| o.hex())
}

/// The per-ref outcome a report-status names: `Ok(())` or `Err(reason)`.
type Report = HashMap<String, Result<(), String>>;

/// Read a report-status: `unpack <status>`, then `ok <ref>` / `ng <ref>
/// <reason>` lines, then a flush-pkt.
///
/// # Errors
/// [`GitError::Wire`] if the remote could not unpack; [`GitError::WireProto`]
/// on a malformed report.
pub(crate) fn read_report<R: Read>(reader: &mut R) -> Result<Report, GitError> {
    let first = read_pkt_line(reader)?.ok_or(GitError::WireProto(
        "report-status ended before the unpack line",
    ))?;
    let first = String::from_utf8_lossy(trim_trailing_newline(&first)).into_owned();
    match first.strip_prefix("unpack ") {
        Some("ok") => {}
        Some(err) => return Err(GitError::Wire(format!("remote could not unpack: {err}"))),
        None => return Err(GitError::WireProto("report-status must open with `unpack`")),
    }
    let mut report = Report::new();
    while let Some(line) = read_pkt_line(reader)? {
        let line = String::from_utf8_lossy(trim_trailing_newline(&line)).into_owned();
        if let Some(name) = line.strip_prefix("ok ") {
            report.insert(name.to_owned(), Ok(()));
        } else if let Some(rest) = line.strip_prefix("ng ") {
            let (name, reason) = rest.split_once(' ').unwrap_or((rest, "rejected"));
            report.insert(name.to_owned(), Err(reason.to_owned()));
        } else {
            return Err(GitError::WireProto("malformed report-status line"));
        }
    }
    Ok(report)
}

/// Wait for `receive-pack` and turn a non-zero exit into an error.
fn reap(mut child: std::process::Child) -> Result<(), GitError> {
    let status = child
        .wait()
        .map_err(|e| GitError::Wire(format!("waiting for receive-pack: {e}")))?;
    if !status.success() {
        return Err(GitError::Wire(format!("receive-pack exited with {status}")));
    }
    Ok(())
}

/// A parsed refspec: `[+]<src>[:<dst>]`, or `:<dst>` to delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refspec {
    /// The local ref or oid to push; `None` deletes `dst`.
    pub src: Option<String>,
    /// The remote ref name as written (`None`: same as `src`).
    pub dst: Option<String>,
    /// A leading `+`: force this update.
    pub force: bool,
}

impl std::str::FromStr for Refspec {
    type Err = GitError;

    /// Parse `[+]<src>[:<dst>]` or `:<dst>`.
    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        let (force, body) = spec
            .strip_prefix('+')
            .map_or((false, spec), |rest| (true, rest));
        let bad = || GitError::BadRef {
            name: spec.to_owned(),
            reason: "expected [+]<src>[:<dst>] or :<dst>",
        };
        let (src, dst) = match body.split_once(':') {
            Some((s, d)) => (s, Some(d)),
            None => (body, None),
        };
        if dst.is_some_and(str::is_empty) || (src.is_empty() && dst.is_none()) {
            return Err(bad());
        }
        if src.is_empty() && force {
            return Err(bad());
        }
        Ok(Self {
            src: (!src.is_empty()).then(|| src.to_owned()),
            dst: dst.map(str::to_owned),
            force,
        })
    }
}

/// Resolve a local `src` name against `local` refs: a full ref name, then
/// `refs/heads/<src>`, then `refs/tags/<src>`, then a 40-hex oid. Returns the
/// full ref name (if it was a ref) and its oid.
#[must_use]
pub fn resolve_src(local: &[(String, GitOid)], src: &str) -> Option<(Option<String>, GitOid)> {
    for candidate in [
        src.to_owned(),
        format!("refs/heads/{src}"),
        format!("refs/tags/{src}"),
    ] {
        if let Some((name, oid)) = local.iter().find(|(n, _)| *n == candidate) {
            return Some((Some(name.clone()), *oid));
        }
    }
    GitOid::from_hex(src).ok().map(|oid| (None, oid))
}

/// The full remote ref name for `dst` (or for `src_ref` when `dst` is absent):
/// a name that already starts with `refs/` is kept; otherwise it goes under
/// `refs/tags/` when the source is a tag and `refs/heads/` otherwise.
#[must_use]
pub fn full_dst(dst: Option<&str>, src_ref: Option<&str>) -> Option<String> {
    let src_is_tag = src_ref.is_some_and(|s| s.starts_with("refs/tags/"));
    let name = match (dst, src_ref) {
        (Some(d), _) => d,
        // `HEAD` alone has no remote counterpart name.
        (None, Some(s)) if s != "HEAD" => s,
        (None, _) => return None,
    };
    if name.starts_with("refs/") {
        Some(name.to_owned())
    } else if src_is_tag {
        Some(format!("refs/tags/{name}"))
    } else {
        Some(format!("refs/heads/{name}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: u8) -> GitOid {
        GitOid::from_bytes([n; 20])
    }

    #[test]
    fn same_value_is_up_to_date() {
        let o = Some(oid(1));
        assert_eq!(
            decide_update("refs/heads/m", o, o, false, false),
            Decision::UpToDate
        );
    }

    #[test]
    fn create_is_always_sent() {
        assert_eq!(
            decide_update("refs/heads/m", None, Some(oid(1)), false, false),
            Decision::Send
        );
        assert_eq!(
            decide_update("refs/tags/v1", None, Some(oid(1)), false, false),
            Decision::Send
        );
    }

    #[test]
    fn branch_moves_only_forward_unless_forced() {
        let (o, n) = (Some(oid(1)), Some(oid(2)));
        assert_eq!(
            decide_update("refs/heads/m", o, n, false, true),
            Decision::Send
        );
        assert_eq!(
            decide_update("refs/heads/m", o, n, false, false),
            Decision::Reject(Rejection::NonFastForward)
        );
        assert_eq!(
            decide_update("refs/heads/m", o, n, true, false),
            Decision::Send
        );
    }

    #[test]
    fn existing_tag_needs_force_even_when_fast_forward() {
        let (o, n) = (Some(oid(1)), Some(oid(2)));
        assert_eq!(
            decide_update("refs/tags/v1", o, n, false, true),
            Decision::Reject(Rejection::TagExists)
        );
        assert_eq!(
            decide_update("refs/tags/v1", o, n, true, false),
            Decision::Send
        );
    }

    #[test]
    fn delete_needs_an_existing_ref() {
        assert_eq!(
            decide_update("refs/heads/m", Some(oid(1)), None, false, false),
            Decision::Send
        );
        for force in [false, true] {
            assert_eq!(
                decide_update("refs/heads/m", None, None, force, false),
                Decision::Reject(Rejection::NoSuchRef)
            );
        }
    }

    #[test]
    fn refspecs_parse() {
        let r: Refspec = "main".parse().unwrap();
        assert_eq!(
            r,
            Refspec {
                src: Some("main".into()),
                dst: None,
                force: false
            }
        );
        let r: Refspec = "+omo/trunk:main".parse().unwrap();
        assert_eq!(
            r,
            Refspec {
                src: Some("omo/trunk".into()),
                dst: Some("main".into()),
                force: true
            }
        );
        let r: Refspec = ":old".parse().unwrap();
        assert_eq!(
            r,
            Refspec {
                src: None,
                dst: Some("old".into()),
                force: false
            }
        );
        for bad in ["", ":", "main:", "+", "+:x"] {
            assert!(bad.parse::<Refspec>().is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn src_resolution_prefers_full_then_heads_then_tags_then_oid() {
        let local = vec![
            ("refs/heads/v1".to_owned(), oid(1)),
            ("refs/tags/v1".to_owned(), oid(2)),
            ("refs/tags/t".to_owned(), oid(3)),
        ];
        assert_eq!(
            resolve_src(&local, "v1"),
            Some((Some("refs/heads/v1".into()), oid(1)))
        );
        assert_eq!(
            resolve_src(&local, "refs/tags/v1"),
            Some((Some("refs/tags/v1".into()), oid(2)))
        );
        assert_eq!(
            resolve_src(&local, "t"),
            Some((Some("refs/tags/t".into()), oid(3)))
        );
        assert_eq!(resolve_src(&local, &oid(9).hex()), Some((None, oid(9))));
        assert_eq!(resolve_src(&local, "nope"), None);
    }

    #[test]
    fn dst_names_follow_the_source_kind() {
        assert_eq!(
            full_dst(Some("main"), Some("refs/heads/x")).as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(
            full_dst(Some("v2"), Some("refs/tags/v1")).as_deref(),
            Some("refs/tags/v2")
        );
        assert_eq!(
            full_dst(None, Some("refs/tags/v1")).as_deref(),
            Some("refs/tags/v1")
        );
        assert_eq!(
            full_dst(Some("refs/x/y"), None).as_deref(),
            Some("refs/x/y")
        );
        assert_eq!(
            full_dst(Some("main"), None).as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(full_dst(None, None), None);
        assert_eq!(full_dst(None, Some("HEAD")), None);
    }

    #[test]
    fn report_status_parses_ok_and_ng() {
        let mut wire = Vec::new();
        write_pkt_line(&mut wire, b"unpack ok\n").unwrap();
        write_pkt_line(&mut wire, b"ok refs/heads/a\n").unwrap();
        write_pkt_line(&mut wire, b"ng refs/heads/b non-fast-forward\n").unwrap();
        write_flush(&mut wire).unwrap();
        let report = read_report(&mut wire.as_slice()).unwrap();
        assert_eq!(report.get("refs/heads/a"), Some(&Ok(())));
        assert_eq!(
            report.get("refs/heads/b"),
            Some(&Err("non-fast-forward".to_owned()))
        );
    }

    #[test]
    fn report_status_unpack_failure_is_an_error() {
        let mut wire = Vec::new();
        write_pkt_line(&mut wire, b"unpack index-pack abnormal exit\n").unwrap();
        write_flush(&mut wire).unwrap();
        assert!(matches!(
            read_report(&mut wire.as_slice()),
            Err(GitError::Wire(_))
        ));
        let mut garbage = Vec::new();
        write_pkt_line(&mut garbage, b"hello\n").unwrap();
        assert!(matches!(
            read_report(&mut garbage.as_slice()),
            Err(GitError::WireProto(_))
        ));
    }
}
