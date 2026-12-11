//! ADR-0013: Mergiraf merge certificates against the real binary.
//!
//! The Mergiraf-guarded tests in omoplata-drivers and omoplata-cli skip when
//! `mergiraf` is not on PATH, so the plain test run never exercises it. This
//! task makes sure the pinned version is present and runs those tests.

use smop::prelude::*;

/// The Mergiraf version CI pins.
pub const VERSION: &str = "0.18.0";

/// Ensure the pinned Mergiraf (installing it if asked), then run its tests.
pub fn run(install: bool) -> Result<()> {
    match installed_version()? {
        Some(v) if v == VERSION => {}
        found if install => {
            if let Some(v) = found {
                eprintln!("warning: mergiraf {v} found; installing the pinned {VERSION}");
            }
            sh::cargo()
                .args(["install", "mergiraf", "--locked", "--version", VERSION])
                .echo()
                .run()?;
        }
        Some(v) => bail!("mergiraf {v} is on PATH but CI pins {VERSION}; rerun with --install"),
        None => bail!("mergiraf is not on PATH; rerun with --install to get {VERSION}"),
    }
    sh::cmd("mergiraf").arg("--version").echo().run()?;
    sh::cargo()
        .args(["test", "-p", "omoplata-drivers"])
        .echo()
        .run()?;
    sh::cargo()
        .args(["test", "-p", "omoplata-cli", "--test", "cli", "mergiraf"])
        .echo()
        .run()?;
    println!("✓ mergiraf: certificate tests passed against {VERSION}");
    Ok(())
}

fn installed_version() -> Result<Option<String>> {
    if path::which("mergiraf").is_err() {
        return Ok(None);
    }
    let out = sh::cmd("mergiraf").arg("--version").output()?;
    Ok(parse_version(&out))
}

/// The first `x.y.z` in `mergiraf --version` output.
fn parse_version(out: &str) -> Option<String> {
    re::find(r"\d+\.\d+\.\d+", out)
        .ok()
        .flatten()
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_version_line() {
        assert_eq!(
            parse_version("mergiraf 0.18.0\n").as_deref(),
            Some("0.18.0")
        );
        assert_eq!(parse_version("no version here"), None);
    }
}
