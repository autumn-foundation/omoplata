//! P9 dynamic validation (design doc §3/§4) and the release smoke test.
//!
//! The repository's own CI acts as a dynamic validator: on a clean,
//! kernel-admitted merge, a passing `--validate` command accepts (exit 0) and a
//! failing one demotes the merge to a Tier-3 semantic conflict (non-zero).

use std::path::{Path, PathBuf};

use smop::prelude::*;

use crate::ws;

/// A clean, line-disjoint three-way merge the kernel admits.
pub struct Fixture {
    _dir: fs::TempDir,
    pub base: PathBuf,
    pub left: PathBuf,
    pub right: PathBuf,
}

impl Fixture {
    pub fn new() -> Result<Self> {
        let dir = fs::temp_dir()?;
        let path = |name: &str| dir.path().join(name);
        let (base, left, right) = (path("base.txt"), path("left.txt"), path("right.txt"));
        fs::write_string(&base, "a\nb\nc\nd\n")?;
        fs::write_string(&left, "A\nb\nc\nd\n")?;
        fs::write_string(&right, "a\nb\nc\nD\n")?;
        Ok(Self {
            _dir: dir,
            base,
            left,
            right,
        })
    }

    /// `omo merge-file base left right [extra...]`.
    pub fn merge(&self, omo: &Path) -> sh::CommandBuilder {
        sh::cmd(omo)
            .arg("merge-file")
            .arg(&self.base)
            .arg(&self.left)
            .arg(&self.right)
    }
}

/// Build the debug `omo` and check both P9 paths.
pub fn run() -> Result<()> {
    sh::cargo()
        .args(["build", "-p", "omoplata-cli", "--bin", "omo"])
        .echo()
        .run()?;
    let omo = ws::target_dir().join("debug").join(ws::host_omo_exe());
    check_validation_paths(&omo)?;
    println!("✓ dynamic-validation: both P9 paths verified");
    Ok(())
}

/// A passing validator accepts; a failing one demotes to a non-zero exit.
pub fn check_validation_paths(omo: &Path) -> Result<()> {
    let fixture = Fixture::new()?;

    println!("== passing validator (true) must accept: exit 0 ==");
    fixture
        .merge(omo)
        .args(["--validate", "true"])
        .run()
        .context("a passing validator must accept the clean merge")?;

    println!("== failing validator (false) must demote to a semantic conflict: non-zero ==");
    let demoted = fixture.merge(omo).args(["--validate", "false"]).capture()?;
    print!("{}", demoted.stdout());
    eprint!("{}", demoted.stderr());
    println!("(exit {})", demoted.code());
    ensure!(
        !demoted.success(),
        "expected demotion to a non-zero exit, but the command succeeded"
    );
    Ok(())
}

/// The release smoke test: `--version` and a clean merge both succeed.
pub fn smoke(omo: &Path) -> Result<()> {
    sh::cmd(omo).arg("--version").echo().run()?;
    Fixture::new()?.merge(omo).echo().run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_sides_edit_disjoint_lines() {
        let fx = Fixture::new().unwrap();
        let base = fs::read_lines(&fx.base).unwrap();
        let left = fs::read_lines(&fx.left).unwrap();
        let right = fs::read_lines(&fx.right).unwrap();
        assert_eq!(base.len(), left.len());
        assert_eq!(base.len(), right.len());
        let changed = |side: &[String]| -> Vec<usize> {
            (0..base.len()).filter(|&i| side[i] != base[i]).collect()
        };
        assert_eq!(changed(&left), [0]);
        assert_eq!(changed(&right), [3]);
    }

    #[test]
    fn fixture_files_are_removed_on_drop() {
        let fx = Fixture::new().unwrap();
        let base = fx.base.clone();
        assert!(base.exists());
        drop(fx);
        assert!(!base.exists());
    }
}
