//! Release builds for the edge prerelease (ADR-0019): build, smoke-test and
//! package `omo` for one target.
//!
//! Each runner is native for its target, so the built binary is executed.

use std::path::{Path, PathBuf};

use smop::prelude::*;

use crate::{validate, ws};

/// The five platforms the edge release ships, in release-notes order.
pub const TARGETS: &[(&str, &str)] = &[
    ("x86_64-unknown-linux-musl", "Linux x86_64 (static)"),
    ("aarch64-unknown-linux-musl", "Linux arm64 (static)"),
    ("x86_64-apple-darwin", "macOS Intel"),
    ("aarch64-apple-darwin", "macOS Apple silicon"),
    ("x86_64-pc-windows-msvc", "Windows x86_64"),
];

/// The archive name for `target`: a zip on Windows, a tar.gz elsewhere.
/// Names carry no version, so the download URL of the newest build is stable.
pub fn archive_name(target: &str) -> String {
    let ext = if target.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("omo-{target}.{ext}")
}

pub fn run(target: &str, out: &Path, install_deps: bool) -> Result<()> {
    if needs_musl_gcc(target) && path::which("musl-gcc").is_err() {
        ensure!(
            install_deps,
            "{target} needs musl-gcc; install musl-tools or rerun with --install-deps"
        );
        sh::run("sudo apt-get update && sudo apt-get install -y musl-tools")?;
    }
    sh::cargo()
        .args(["build", "--release", "--locked", "-p", "omoplata-cli"])
        .args(["--bin", "omo", "--target", target])
        .echo()
        .run()?;
    let bin = ws::target_dir()
        .join(target)
        .join("release")
        .join(ws::omo_exe(target));
    validate::smoke(&bin)?;
    let archive = package(target, &bin, out)?;
    println!("✓ dist: {}", archive.display());
    Ok(())
}

/// Musl targets built on Linux link through `musl-gcc` (from musl-tools).
fn needs_musl_gcc(target: &str) -> bool {
    cfg!(target_os = "linux") && target.contains("musl")
}

/// Stage `omo-<target>/{omo, README.md, LICENSE}` and archive it into `out`.
fn package(target: &str, bin: &Path, out: &Path) -> Result<PathBuf> {
    let stage = fs::temp_dir()?;
    let name = format!("omo-{target}");
    let dir = stage.path().join(&name);
    fs::create_dir_all(&dir)?;
    for doc in ["README.md", "LICENSE"] {
        fs::copy(ws::root().join(doc), dir.join(doc))?;
    }
    fs::copy(bin, dir.join(ws::omo_exe(target)))?;

    fs::create_dir_all(out)?;
    let archive = out.join(archive_name(target));
    fs::remove_if_exists(&archive)?;
    // Archive the stage root, so every entry sits under `omo-<target>/`.
    if target.contains("windows") {
        archive::create_zip(stage.path(), &archive)?;
    } else {
        archive::create_tar_gz(stage.path(), &archive)?;
    }
    Ok(archive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names_match_the_release_urls() {
        assert_eq!(
            archive_name("x86_64-unknown-linux-musl"),
            "omo-x86_64-unknown-linux-musl.tar.gz"
        );
        assert_eq!(
            archive_name("x86_64-pc-windows-msvc"),
            "omo-x86_64-pc-windows-msvc.zip"
        );
    }

    #[test]
    fn only_musl_targets_need_musl_gcc() {
        assert_eq!(
            needs_musl_gcc("x86_64-unknown-linux-musl"),
            cfg!(target_os = "linux")
        );
        assert!(!needs_musl_gcc("x86_64-unknown-linux-gnu"));
        assert!(!needs_musl_gcc("x86_64-pc-windows-msvc"));
    }

    #[test]
    fn ships_five_distinct_targets() {
        let mut targets: Vec<&str> = TARGETS.iter().map(|(t, _)| *t).collect();
        targets.sort_unstable();
        targets.dedup();
        assert_eq!(targets.len(), 5);
    }

    fn fake_bin() -> (fs::TempDir, PathBuf) {
        let dir = fs::temp_dir().unwrap();
        let bin = dir.path().join("omo");
        fs::write_string(&bin, "#!/bin/sh\n").unwrap();
        (dir, bin)
    }

    #[test]
    fn tarball_holds_the_binary_and_docs_under_one_dir() {
        let (_bin_dir, bin) = fake_bin();
        let out = fs::temp_dir().unwrap();
        let target = "x86_64-unknown-linux-musl";
        let archive = package(target, &bin, out.path()).unwrap();
        assert_eq!(archive, out.path().join(archive_name(target)));

        let unpacked = fs::temp_dir().unwrap();
        archive::extract_tar_gz(&archive, unpacked.path()).unwrap();
        let root = unpacked.path().join(format!("omo-{target}"));
        for file in ["omo", "README.md", "LICENSE"] {
            assert!(root.join(file).is_file(), "{file} missing from the tarball");
        }
    }

    #[test]
    fn zip_holds_the_exe_and_docs_under_one_dir() {
        let (_bin_dir, bin) = fake_bin();
        let out = fs::temp_dir().unwrap();
        let target = "x86_64-pc-windows-msvc";
        let archive = package(target, &bin, out.path()).unwrap();

        let unpacked = fs::temp_dir().unwrap();
        archive::extract_zip(&archive, unpacked.path()).unwrap();
        let root = unpacked.path().join(format!("omo-{target}"));
        for file in ["omo.exe", "README.md", "LICENSE"] {
            assert!(root.join(file).is_file(), "{file} missing from the zip");
        }
    }

    #[test]
    fn repackaging_replaces_the_old_archive() {
        let (_bin_dir, bin) = fake_bin();
        let out = fs::temp_dir().unwrap();
        let target = "aarch64-apple-darwin";
        let first = package(target, &bin, out.path()).unwrap();
        let second = package(target, &bin, out.path()).unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::walk(out.path()).unwrap().len(), 1);
    }
}
