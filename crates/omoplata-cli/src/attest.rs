//! Attested approvals in the CLI (ADR-0018): `omo key`, `omo reviewer`, the
//! signing half of `omo approve --sign-key`, and the evidence every landing
//! path hands the queue gate.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Subcommand;
use omoplata_identity::{
    ApprovalStatement, Change, ChangeGraph, ChangeId, CommitId, Phase, PublicKey, SigningKey,
    Submission,
};
use omoplata_store::Repository;
use omoplata_work::{AttestedReviewers, QueuePolicy, ReviewerKeyring};

/// The environment variable naming a default signing-key file for
/// `omo approve`.
pub(crate) const SIGNING_KEY_ENV: &str = "OMO_SIGNING_KEY";

/// `omo key …` — reviewer signing keys (ADR-0018).
#[derive(Debug, Subcommand)]
pub(crate) enum KeyCommand {
    /// Generate a signing key, write its secret to a file readable only by
    /// you, and print the public key to register with `omo reviewer add`.
    Generate {
        /// Where to write the secret key file.
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Print the public key of a secret key file.
    Show {
        /// The secret key file.
        path: PathBuf,
    },
}

/// `omo reviewer …` — the keys this repository trusts for each reviewer when
/// a queue requires attested approval (ADR-0018).
#[derive(Debug, Subcommand)]
pub(crate) enum ReviewerCommand {
    /// Trust a public key (`ed25519:…`) for a reviewer name.
    Add {
        /// The reviewer name, as given to `omo approve --by`.
        name: String,
        /// The reviewer's public key, as printed by `omo key generate`.
        key: String,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// List trusted reviewers and their keys.
    List {
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Stop trusting one key of a reviewer, or all of them.
    Remove {
        /// The reviewer name.
        name: String,
        /// The key to remove; all of the reviewer's keys when omitted.
        key: Option<String>,
        /// Repository directory (defaults to the current directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
}

/// Run an `omo key` subcommand.
pub(crate) fn run_key(action: KeyCommand) -> anyhow::Result<i32> {
    match action {
        KeyCommand::Generate { out, force } => {
            let key = SigningKey::generate()?;
            write_secret(&out, &key.to_file_text(), force)?;
            println!("{}", key.public_key());
            eprintln!(
                "wrote secret key to {}; register the public key with \
                 `omo reviewer add <name> {}` on the landing authority",
                out.display(),
                key.public_key()
            );
        }
        KeyCommand::Show { path } => println!("{}", read_signing_key(&path)?.public_key()),
    }
    Ok(crate::exit::OK)
}

/// Run an `omo reviewer` subcommand.
pub(crate) fn run_reviewer(action: ReviewerCommand) -> anyhow::Result<i32> {
    match action {
        ReviewerCommand::Add { name, key, repo } => {
            let repo = Repository::open(resolve_dir_path(repo)?)?;
            let key: PublicKey = key.parse().context("invalid reviewer key")?;
            let new = ReviewerKeyring::mutate_locked(&repo, |k| k.add(&name, key))?;
            println!(
                "{} {key} for reviewer {name}",
                if new { "trusted" } else { "already trusted" }
            );
        }
        ReviewerCommand::List { repo } => {
            let repo = Repository::open(resolve_dir_path(repo)?)?;
            let keyring = ReviewerKeyring::load_in(&repo)?;
            for (name, keys) in keyring.entries() {
                for key in keys {
                    println!("{name}  {key}");
                }
            }
        }
        ReviewerCommand::Remove { name, key, repo } => {
            let repo = Repository::open(resolve_dir_path(repo)?)?;
            let key: Option<PublicKey> = key
                .map(|k| k.parse())
                .transpose()
                .context("invalid reviewer key")?;
            let n = ReviewerKeyring::mutate_locked(&repo, |k| Ok(k.remove(&name, key)))?;
            if n == 0 {
                anyhow::bail!("reviewer {name} has no such trusted key");
            }
            println!(
                "removed {n} key{} for reviewer {name}",
                if n == 1 { "" } else { "s" }
            );
        }
    }
    Ok(crate::exit::OK)
}

fn resolve_dir_path(repo: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match repo {
        Some(p) => Ok(p),
        None => std::env::current_dir().context("could not determine current directory"),
    }
}

/// Write a secret key file, readable only by its owner on Unix.
fn write_secret(path: &Path, text: &str, force: bool) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    if force {
        opts.create(true).truncate(true);
    } else {
        opts.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("could not create key file {}", path.display()))?;
    // `mode` applies only to a newly created file: tighten an existing one
    // (`--force`) before the secret is written into it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("could not restrict key file {}", path.display()))?;
    }
    file.write_all(text.as_bytes())
        .with_context(|| format!("could not write key file {}", path.display()))?;
    Ok(())
}

/// Read a secret key file.
pub(crate) fn read_signing_key(path: &Path) -> anyhow::Result<SigningKey> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read signing key {}", path.display()))?;
    SigningKey::from_file_text(&text)
        .with_context(|| format!("{} is not an omoplata signing key", path.display()))
}

/// The signing key `omo approve` should use: `--sign-key`, else
/// `$OMO_SIGNING_KEY`, else none (an unsigned approval).
pub(crate) fn signing_key_for(flag: Option<PathBuf>) -> anyhow::Result<Option<SigningKey>> {
    let path = flag.or_else(|| {
        std::env::var_os(SIGNING_KEY_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    path.map(|p| read_signing_key(&p)).transpose()
}

/// The `(change, tip)` pairs of `sub` as recorded in `refs` (changes with no
/// recorded tip are left out, and sign as having none).
pub(crate) fn tips_in(
    sub: &Submission,
    refs: &BTreeMap<String, CommitId>,
) -> Vec<(ChangeId, CommitId)> {
    sub.changes
        .iter()
        .filter_map(|c| refs.get(c.as_str()).map(|t| (c.clone(), t.clone())))
        .collect()
}

/// Sign `sub` as `reviewer` over its changes' tips in `refs` and attach the
/// attestation. Returns whether it was new.
pub(crate) fn sign(
    sub: &mut Submission,
    reviewer: &str,
    key: &SigningKey,
    refs: &BTreeMap<String, CommitId>,
) -> bool {
    let statement = ApprovalStatement::new(sub, &tips_in(sub, refs), reviewer);
    sub.attest(key.attest(&statement))
}

/// The attestation evidence for `sub` landing through `policy`, with its
/// changes at `tips`, checked against `repo`'s trusted keyring. Empty (and
/// never consulted) for a queue that does not require attestation.
pub(crate) fn evidence(
    repo: &Repository,
    policy: &QueuePolicy,
    sub: &Submission,
    tips: &[(ChangeId, CommitId)],
) -> anyhow::Result<AttestedReviewers> {
    if !policy.require_attested {
        return Ok(AttestedReviewers::none());
    }
    let keyring = ReviewerKeyring::load_in(repo)?;
    let mut cg = ChangeGraph::new();
    for (c, t) in tips {
        cg.add_change(Change::new(c.clone(), vec![t.clone()], Phase::Draft));
    }
    Ok(policy.attested_reviewers(sub, &cg, &keyring))
}

/// Refuse when `refs` no longer holds exactly the pushed `tips`: a concurrent
/// push moved a change after this push's approval gate checked it, so
/// reconciling from `refs` would land content the gate never saw.
pub(crate) fn require_unmoved(
    refs: &BTreeMap<String, CommitId>,
    tips: &[(ChangeId, CommitId)],
) -> anyhow::Result<()> {
    for (cid, tip) in tips {
        if refs.get(cid.as_str()) != Some(tip) {
            anyhow::bail!(
                "push refused: change {cid} was moved by a concurrent push after this one \
                 was checked; push again"
            );
        }
    }
    Ok(())
}

/// Ref namespaces the repository itself owns: queue heads, landings, remote
/// tracking, the git bridge and resolutions. A pushed change id must not name
/// one, because its tip is written to the ref of the same name.
pub(crate) const RESERVED_REF_PREFIXES: &[&str] = &[
    "public/",
    "reconciled/",
    "remotes/",
    "git/",
    "omo/",
    "resolve/",
    "refs/",
];

/// Refuse a push whose tips move anything but the submission's own change
/// refs: every tip must name one of the submission's changes, at most once,
/// and no change id may alias an authority-owned ref
/// ([`RESERVED_REF_PREFIXES`]). Otherwise unreviewed content could reach a
/// queue head around the approval gate, which checks only the submission.
pub(crate) fn require_own_refs(
    submission: &Submission,
    tips: &[(ChangeId, CommitId)],
) -> anyhow::Result<()> {
    if let Some(cid) = submission.changes.iter().find(|c| {
        RESERVED_REF_PREFIXES
            .iter()
            .any(|p| c.as_str().starts_with(p))
    }) {
        anyhow::bail!(
            "push refused: change id {cid} is in a namespace the repository reserves \
             ({})",
            RESERVED_REF_PREFIXES.join(", ")
        );
    }
    let mut seen: std::collections::BTreeSet<&ChangeId> = std::collections::BTreeSet::new();
    for (cid, _) in tips {
        if !submission.changes.contains(cid) {
            anyhow::bail!(
                "push refused: tip for {cid} is not a change of submission {}",
                submission.id
            );
        }
        if !seen.insert(cid) {
            anyhow::bail!("push refused: change {cid} has more than one tip");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omoplata_identity::SubmissionId;

    fn sub(changes: &[&str]) -> Submission {
        Submission::new(
            SubmissionId::new("s"),
            "t",
            changes.iter().map(|c| ChangeId::new(*c)).collect(),
            "a",
        )
    }

    fn tip(c: &str) -> (ChangeId, CommitId) {
        (ChangeId::new(c), CommitId::new("sha256:a"))
    }

    #[test]
    fn own_refs_only() {
        assert!(require_own_refs(&sub(&["ws/dev", "c1"]), &[tip("ws/dev"), tip("c1")]).is_ok());
        let err = require_own_refs(&sub(&["c1"]), &[tip("c1"), tip("reconciled/trunk")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a change of submission"), "{err}");
        let err = require_own_refs(&sub(&["c1"]), &[tip("c1"), tip("c1")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("more than one tip"), "{err}");
    }

    #[test]
    fn change_ids_cannot_alias_reserved_refs() {
        for name in [
            "reconciled/release",
            "public/c1",
            "remotes/o/x",
            "git/main",
            "omo/trunk",
        ] {
            let err = require_own_refs(&sub(&[name]), &[tip(name)])
                .unwrap_err()
                .to_string();
            assert!(err.contains("reserves"), "{name}: {err}");
        }
    }

    #[test]
    fn moved_or_missing_tip_is_refused() {
        let tips = vec![(ChangeId::new("c1"), CommitId::new("sha256:a"))];
        let mut refs = BTreeMap::new();
        assert!(require_unmoved(&refs, &tips).is_err(), "missing");
        refs.insert("c1".to_owned(), CommitId::new("sha256:b"));
        let err = require_unmoved(&refs, &tips).unwrap_err().to_string();
        assert!(err.contains("moved by a concurrent push"), "{err}");
        refs.insert("c1".to_owned(), CommitId::new("sha256:a"));
        assert!(require_unmoved(&refs, &tips).is_ok());
    }
}
