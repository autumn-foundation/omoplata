//! Workspace paths shared by the tasks.

use std::path::{Path, PathBuf};

use smop::prelude::*;

/// The workspace root: the parent of this crate's manifest directory.
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// Run every task from the workspace root, so relative paths such as `dist`
/// and `verus/` mean the same thing wherever `cargo xtask` was started.
pub fn enter_root() -> Result<()> {
    let root = root();
    std::env::set_current_dir(&root)
        .with_context(|| format!("cannot enter the workspace root {}", root.display()))
}

/// Cargo's target directory, honouring `CARGO_TARGET_DIR`.
pub fn target_dir() -> PathBuf {
    target_dir_from(std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
}

fn target_dir_from(env: Option<PathBuf>) -> PathBuf {
    match env {
        Some(dir) if dir.is_absolute() => dir,
        Some(dir) => root().join(dir),
        None => root().join("target"),
    }
}

/// The file name of the `omo` binary on `target` (`omo.exe` on Windows).
pub fn omo_exe(target: &str) -> &'static str {
    if target.contains("windows") {
        "omo.exe"
    } else {
        "omo"
    }
}

/// The file name of the `omo` binary on the host running xtask.
pub const fn host_omo_exe() -> &'static str {
    if cfg!(windows) {
        "omo.exe"
    } else {
        "omo"
    }
}

/// Build the debug `omo` and return the path of the binary.
pub fn build_debug_omo() -> Result<PathBuf> {
    sh::cargo()
        .args(["build", "-p", "omoplata-cli", "--bin", "omo"])
        .echo()
        .run()?;
    Ok(target_dir().join("debug").join(host_omo_exe()))
}

/// Build `omo` with the `checked` profile: optimized, with assertions and
/// overflow checks. Returns the path of the binary.
pub fn build_checked_omo() -> Result<PathBuf> {
    sh::cargo()
        .args(["build", "-p", "omoplata-cli", "--bin", "omo"])
        .args(["--profile", "checked"])
        .echo()
        .run()?;
    Ok(target_dir().join("checked").join(host_omo_exe()))
}

/// The `omo` binary a task was given, as an absolute path, or a new build.
pub fn omo_or_build(omo: Option<&Path>, build: fn() -> Result<PathBuf>) -> Result<PathBuf> {
    omo.map_or_else(build, |omo| {
        omo.canonicalize()
            .with_context(|| format!("no omo binary at {}", omo.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_holds_the_workspace_manifest() {
        let manifest = fs::read_string(root().join("Cargo.toml")).unwrap();
        assert!(manifest.contains("[workspace]"));
        assert!(manifest.contains("\"xtask\""));
    }

    #[test]
    fn target_dir_defaults_under_the_root() {
        assert_eq!(target_dir_from(None), root().join("target"));
    }

    #[test]
    fn relative_target_dir_is_resolved_against_the_root() {
        assert_eq!(
            target_dir_from(Some(PathBuf::from("out"))),
            root().join("out")
        );
    }

    #[test]
    fn absolute_target_dir_is_kept() {
        let abs = root().join("elsewhere");
        assert_eq!(target_dir_from(Some(abs.clone())), abs);
    }

    #[test]
    fn windows_binaries_get_an_exe_suffix() {
        assert_eq!(omo_exe("x86_64-pc-windows-msvc"), "omo.exe");
        assert_eq!(omo_exe("aarch64-apple-darwin"), "omo");
        assert_eq!(omo_exe("x86_64-unknown-linux-musl"), "omo");
    }
}
