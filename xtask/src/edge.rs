//! Publishing the rolling `edge` prerelease (ADR-0019).
//!
//! `checksums` writes `SHA256SUMS` over the downloaded archives; `publish`
//! moves the `edge` tag to the built commit and creates or updates the GitHub
//! prerelease with `gh`, replacing its assets in place.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use smop::prelude::*;

use crate::dist;

#[derive(Debug, Subcommand)]
pub enum Step {
    /// Write `SHA256SUMS` over every `omo-*` archive in `--dist`.
    Checksums {
        #[arg(long, default_value = "dist")]
        dist: PathBuf,
    },
    /// Move the `edge` tag and upload `--dist` to the prerelease (needs `gh`
    /// and `GH_TOKEN`; CI only).
    Publish {
        #[arg(long, default_value = "dist")]
        dist: PathBuf,
        /// The commit to publish. Default: `GITHUB_SHA`.
        #[arg(long)]
        sha: Option<String>,
    },
}

pub fn run(step: Step) -> Result<()> {
    match step {
        Step::Checksums { dist } => checksums(&dist).map(|_| ()),
        Step::Publish { dist, sha } => {
            let sha = match sha {
                Some(sha) => sha,
                None => std::env::var("GITHUB_SHA")
                    .context("pass --sha or set GITHUB_SHA to the commit to publish")?,
            };
            publish(&dist, &sha)
        }
    }
}

/// Write `<dist>/SHA256SUMS` in `sha256sum` format and return its path.
fn checksums(dist: &Path) -> Result<PathBuf> {
    let mut lines = Vec::new();
    for name in archives(dist)? {
        let digest = hash::sha256_file(dist.join(&name))?;
        lines.push(sums_line(&digest, &name));
    }
    ensure!(!lines.is_empty(), "no omo-* archives in {}", dist.display());
    let out = dist.join("SHA256SUMS");
    fs::write_string(&out, lines.concat())?;
    print!("{}", fs::read_string(&out)?);
    Ok(out)
}

/// The `omo-*` file names directly in `dist`, sorted.
fn archives(dist: &Path) -> Result<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(dist)
        .with_context(|| format!("cannot read {}", dist.display()))?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("omo-"))
        .collect();
    names.sort();
    Ok(names)
}

/// One `sha256sum` line: digest, two spaces, name.
fn sums_line(digest: &str, name: &str) -> String {
    format!("{digest}  {name}\n")
}

fn publish(dist: &Path, sha: &str) -> Result<()> {
    ensure!(
        dist.join("SHA256SUMS").is_file(),
        "run `cargo xtask edge checksums` first"
    );
    sh::cmd("git")
        .args(["tag", "-f", "edge", sha])
        .echo()
        .run()?;
    sh::cmd("git")
        .args(["push", "-f", "origin", "refs/tags/edge"])
        .echo()
        .run()?;

    let notes_file = fs::temp_dir()?;
    let notes_path = notes_file.path().join("notes.md");
    let stamp = time::format(&time::now(), "%Y-%m-%dT%H:%MZ");
    fs::write_string(&notes_path, notes(sha, &stamp))?;
    let title = format!("edge ({})", short(sha));

    let exists = sh::cmd("gh")
        .args(["release", "view", "edge"])
        .quiet()
        .success()?;
    let gh = sh::cmd("gh").arg("release");
    let gh = if exists {
        gh.args(["edit", "edge", "--prerelease"])
    } else {
        gh.args(["create", "edge", "--prerelease", "--verify-tag"])
    };
    gh.args(["--title", &title, "--notes-file"])
        .arg(&notes_path)
        .echo()
        .run()?;

    let mut upload = sh::cmd("gh").args(["release", "upload", "edge", "--clobber"]);
    for name in archives(dist)?.into_iter().chain(["SHA256SUMS".into()]) {
        upload = upload.arg(dist.join(name));
    }
    upload.echo().run()?;
    println!("✓ edge: published {title}");
    Ok(())
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The prerelease notes for commit `sha` built at `stamp`.
fn notes(sha: &str, stamp: &str) -> String {
    let mut out = format!(
        "Rolling build of `main` at {sha} ({stamp}).\n\n\
         This is an unstable prerelease rebuilt on every push to `main`; \
         assets are replaced in place.\n\n\
         | Platform | Asset |\n|---|---|\n"
    );
    for (target, platform) in dist::TARGETS {
        let _ = writeln!(out, "| {platform} | `{}` |", dist::archive_name(target));
    }
    out.push_str("\nVerify with `sha256sum -c SHA256SUMS --ignore-missing`.\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_list_every_platform_and_the_commit() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let text = notes(sha, "2026-12-11T17:00Z");
        assert!(text.starts_with(&format!(
            "Rolling build of `main` at {sha} (2026-12-11T17:00Z)."
        )));
        for (target, platform) in dist::TARGETS {
            assert!(text.contains(&format!(
                "| {platform} | `{}` |",
                dist::archive_name(target)
            )));
        }
        assert!(text.contains("| Windows x86_64 | `omo-x86_64-pc-windows-msvc.zip` |"));
        assert!(text.ends_with("--ignore-missing`.\n"));
    }

    #[test]
    fn short_sha_is_seven_chars_and_tolerates_short_input() {
        assert_eq!(short("0123456789abcdef"), "0123456");
        assert_eq!(short("abc"), "abc");
    }

    #[test]
    fn checksums_match_sha256sum_format() {
        let dist = fs::temp_dir().unwrap();
        fs::write_string(dist.path().join("omo-b.tar.gz"), "bbb").unwrap();
        fs::write_string(dist.path().join("omo-a.zip"), "aaa").unwrap();
        fs::write_string(dist.path().join("unrelated.txt"), "x").unwrap();

        let out = checksums(dist.path()).unwrap();
        let text = fs::read_string(out).unwrap();
        assert_eq!(
            text,
            format!(
                "{}  omo-a.zip\n{}  omo-b.tar.gz\n",
                hash::sha256("aaa"),
                hash::sha256("bbb")
            )
        );
    }

    #[test]
    fn checksums_refuse_an_empty_dist() {
        let dist = fs::temp_dir().unwrap();
        assert!(checksums(dist.path()).is_err());
    }

    #[test]
    fn rerunning_checksums_does_not_hash_its_own_output() {
        let dist = fs::temp_dir().unwrap();
        fs::write_string(dist.path().join("omo-a.zip"), "aaa").unwrap();
        let first = fs::read_string(checksums(dist.path()).unwrap()).unwrap();
        let second = fs::read_string(checksums(dist.path()).unwrap()).unwrap();
        assert_eq!(first, second);
    }
}
