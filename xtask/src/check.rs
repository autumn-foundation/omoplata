//! The `build` CI job (format, lint, test) and coverage.

use std::path::Path;

use smop::prelude::*;

/// `fmt`, then `clippy`, then `test`: the `build` CI job.
pub fn ci(all_features: bool) -> Result<()> {
    fmt(false)?;
    clippy(all_features)?;
    test()?;
    println!("✓ ci: fmt, clippy and test passed");
    Ok(())
}

/// Check (or, with `fix`, apply) rustfmt over the whole workspace.
pub fn fmt(fix: bool) -> Result<()> {
    sh::cargo().args(fmt_args(fix)).echo().run()
}

/// Clippy over every target with warnings denied.
pub fn clippy(all_features: bool) -> Result<()> {
    sh::cargo().args(clippy_args(all_features)).echo().run()
}

/// The whole test suite.
pub fn test() -> Result<()> {
    sh::cargo().args(["test", "--all"]).echo().run()
}

/// Line coverage of the workspace tests through cargo-llvm-cov.
pub fn coverage(fail_under: Option<u8>, lcov: Option<&Path>) -> Result<()> {
    if sh::cargo()
        .args(["llvm-cov", "--version"])
        .quiet()
        .success()
        .ok()
        != Some(true)
    {
        bail!(
            "cargo-llvm-cov is not installed; run `cargo install cargo-llvm-cov --locked` \
             (and `rustup component add llvm-tools-preview`)"
        );
    }
    sh::cargo().args(coverage_args(fail_under)).echo().run()?;
    if let Some(path) = lcov {
        // Reuses the profile data of the run above; no tests run again.
        sh::cargo()
            .args(["llvm-cov", "report", "--lcov", "--output-path"])
            .arg(path)
            .echo()
            .run()?;
    }
    Ok(())
}

fn fmt_args(fix: bool) -> Vec<&'static str> {
    if fix {
        vec!["fmt", "--all"]
    } else {
        vec!["fmt", "--all", "--", "--check"]
    }
}

fn clippy_args(all_features: bool) -> Vec<&'static str> {
    let mut args = vec!["clippy", "--all-targets"];
    if all_features {
        args.push("--all-features");
    }
    args.extend(["--", "-D", "warnings"]);
    args
}

fn coverage_args(fail_under: Option<u8>) -> Vec<String> {
    let mut args: Vec<String> = ["llvm-cov", "--workspace", "--exclude", "xtask"]
        .map(String::from)
        .into();
    if let Some(min) = fail_under {
        args.extend(["--fail-under-lines".into(), min.to_string()]);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_checks_by_default_and_writes_with_fix() {
        assert_eq!(fmt_args(false), ["fmt", "--all", "--", "--check"]);
        assert_eq!(fmt_args(true), ["fmt", "--all"]);
    }

    #[test]
    fn clippy_denies_warnings_with_and_without_all_features() {
        assert_eq!(
            clippy_args(true),
            [
                "clippy",
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings"
            ]
        );
        assert_eq!(
            clippy_args(false),
            ["clippy", "--all-targets", "--", "-D", "warnings"]
        );
    }

    #[test]
    fn coverage_gate_is_optional() {
        assert_eq!(
            coverage_args(None),
            ["llvm-cov", "--workspace", "--exclude", "xtask"]
        );
        assert_eq!(
            coverage_args(Some(85)),
            [
                "llvm-cov",
                "--workspace",
                "--exclude",
                "xtask",
                "--fail-under-lines",
                "85"
            ]
        );
    }
}
