//! R1b: build Verus and machine-check the verified models in `verus/`.
//!
//! The models live outside the cargo workspace; only the Verus binary reads
//! them. Toolchain pins come from the Verus checkout itself: its
//! `rust-toolchain.toml` names the Rust version and `source/tools/get-z3.sh`
//! names the Z3 version, which is installed from `PyPI` (`z3-solver` ships the
//! exact binary, and GitHub's Z3 release host is blocked in some sandboxes).

use std::path::{Path, PathBuf};

use smop::prelude::*;

use crate::ws;

/// The Verus fork CI builds.
pub const REPO: &str = "https://github.com/madmax983/verus";

/// Environment a parent `cargo` run sets that would pin the wrong toolchain
/// or target directory for Verus's own build.
const CARGO_ENV: &[&str] = &[
    "CARGO",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_PKG_NAME",
    "CARGO_TARGET_DIR",
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTDOC",
    "RUSTUP_TOOLCHAIN",
];

#[derive(Debug, Subcommand)]
pub enum Step {
    /// Clone and build Verus, then check every model (the CI job).
    All {
        #[command(flatten)]
        src: Src,
    },
    /// Clone Verus, install its pinned Rust toolchain and Z3, and build it.
    Setup {
        #[command(flatten)]
        src: Src,
    },
    /// Check every `verus/omoplata_*_model.rs`.
    Verify {
        #[command(flatten)]
        src: Src,
        /// The Verus binary. Default: `VERUS_BIN`, then the build under
        /// `--src`, then `verus` on PATH.
        #[arg(long)]
        verus: Option<PathBuf>,
        /// The Z3 binary. Default: `VERUS_Z3_PATH`, else the Z3 next to Verus.
        #[arg(long)]
        z3: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
pub struct Src {
    /// Where the Verus checkout lives (relative to the workspace root).
    /// Default: `VERUS_SRC`, else
    /// `~/.cache/omoplata/verus-src`. It must be outside this workspace, or
    /// cargo would treat Verus's crates as unlisted members of it.
    #[arg(long)]
    src: Option<PathBuf>,
}

impl Src {
    /// The checkout as an absolute path (a relative one is taken from the
    /// workspace root), since the build steps run from inside it.
    fn dir(&self) -> PathBuf {
        let dir = self
            .src
            .clone()
            .or_else(|| std::env::var_os("VERUS_SRC").map(PathBuf::from))
            .unwrap_or_else(default_src);
        absolute_from(&ws::root(), dir)
    }
}

fn absolute_from(base: &Path, dir: PathBuf) -> PathBuf {
    if dir.is_absolute() {
        dir
    } else {
        base.join(dir)
    }
}

fn default_src() -> PathBuf {
    path::home().join(".cache/omoplata/verus-src")
}

pub fn run(step: Step) -> Result<()> {
    match step {
        Step::All { src } => {
            let built = setup(&src.dir())?;
            verify(&built.verus, Some(&built.z3))
        }
        Step::Setup { src } => {
            let built = setup(&src.dir())?;
            println!("VERUS_BIN={}", built.verus.display());
            println!("VERUS_Z3_PATH={}", built.z3.display());
            Ok(())
        }
        Step::Verify { src, verus, z3 } => {
            let verus = verus
                .or_else(|| std::env::var_os("VERUS_BIN").map(PathBuf::from))
                .unwrap_or_else(|| {
                    let built = verus_bin(&src.dir());
                    if built.exists() {
                        built
                    } else {
                        PathBuf::from("verus")
                    }
                });
            let z3 = z3.or_else(|| std::env::var_os("VERUS_Z3_PATH").map(PathBuf::from));
            verify(&verus, z3.as_deref())
        }
    }
}

struct Built {
    verus: PathBuf,
    z3: PathBuf,
}

fn verus_bin(src: &Path) -> PathBuf {
    src.join("source/target-verus/release/verus")
}

fn clean(mut cmd: sh::CommandBuilder) -> sh::CommandBuilder {
    for key in CARGO_ENV {
        cmd = cmd.env_remove(key);
    }
    cmd
}

fn setup(src: &Path) -> Result<Built> {
    if !src.join(".git").exists() {
        sh::cmd("git")
            .args(["clone", "--depth", "1", REPO])
            .arg(src)
            .echo()
            .run()?;
    }

    let toolchain = rust_toolchain(&fs::read_string(src.join("rust-toolchain.toml"))?)?;
    clean(sh::cmd("rustup"))
        .args(["toolchain", "install", &toolchain, "--profile", "minimal"])
        .args(["--component", "rustc-dev,rustfmt,llvm-tools"])
        .echo()
        .run()?;

    let z3_version = z3_version(&fs::read_string(src.join("source/tools/get-z3.sh"))?)?;
    let z3 = ensure_z3(&z3_version)?;

    // What `source ../tools/activate && vargo build --release` does, without
    // needing bash: build vargo, then build Verus with vargo first on PATH.
    let vargo_dir = src.join("tools/vargo");
    clean(sh::cmd("cargo"))
        .args(["build", "--release"])
        .dir(&vargo_dir)
        .echo()
        .run()?;
    let vargo_bin = vargo_dir.join("target/release");
    let path = std::env::join_paths(std::iter::once(vargo_bin.clone()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))?;
    clean(sh::cmd(vargo_bin.join("vargo")))
        .args(["build", "--release"])
        .dir(src.join("source"))
        .env("PATH", path)
        .env("VERUS_Z3_PATH", &z3)
        .echo()
        .run()?;

    let verus = verus_bin(src);
    ensure!(
        verus.exists(),
        "vargo finished but {} is missing",
        verus.display()
    );
    Ok(Built { verus, z3 })
}

/// Find a Z3 of exactly `version`, installing it from `PyPI` if needed.
fn ensure_z3(version: &str) -> Result<PathBuf> {
    if let Some(z3) = find_z3(version) {
        return Ok(z3);
    }
    sh::cmd("python3")
        .args(["-m", "pip", "install", "--user"])
        .arg(format!("z3-solver=={version}"))
        .echo()
        .run()?;
    find_z3(version).with_context(|| {
        format!(
            "installed z3-solver=={version} but no matching z3 is on PATH or in the pip user base"
        )
    })
}

fn find_z3(version: &str) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = path::which("z3").into_iter().collect();
    if let Ok(base) = sh::cmd("python3")
        .args(["-m", "site", "--user-base"])
        .output()
    {
        candidates.push(Path::new(base.trim()).join("bin/z3"));
    }
    for z3 in candidates {
        if !z3.exists() {
            continue;
        }
        let Ok(out) = sh::cmd(&z3).arg("--version").output() else {
            continue;
        };
        if out.contains(version) {
            println!("== z3 {version} at {}", z3.display());
            return Some(z3);
        }
    }
    None
}

/// Check every model with `verus`; fails on the first theorem that does not
/// verify.
fn verify(verus: &Path, z3: Option<&Path>) -> Result<()> {
    let with_z3 = |cmd: sh::CommandBuilder| match z3 {
        Some(z3) => cmd.env("VERUS_Z3_PATH", z3),
        None => cmd,
    };
    let version = with_z3(clean(sh::cmd(verus)))
        .arg("--version")
        .output()
        .with_context(|| {
            format!(
                "cannot run Verus at {}; build it with `cargo xtask verus setup` or set VERUS_BIN",
                verus.display()
            )
        })?;
    println!("== verus {}", version.replace('\n', " "));
    println!(
        "== z3    {}",
        z3.map_or_else(|| "<bundled>".into(), |p| p.display().to_string())
    );

    let models = models(&ws::root().join("verus"))?;
    ensure!(
        !models.is_empty(),
        "no verus/omoplata_*_model.rs files found"
    );
    for model in &models {
        println!("== checking {}", model.display());
        with_z3(clean(sh::cmd(verus))).arg(model).run()?;
    }
    println!("✓ verus: all {} models verified", models.len());
    Ok(())
}

/// Every standalone model in `dir`, sorted. Discovered rather than listed, so
/// a new model cannot be left out of CI by forgetting to register it.
fn models(dir: &Path) -> Result<Vec<PathBuf>> {
    let pattern = dir.join("omoplata_*_model.rs");
    let pattern = pattern
        .to_str()
        .context("the verus/ path is not valid UTF-8")?;
    let mut found = fs::glob(pattern)?;
    found.sort();
    Ok(found)
}

/// The `1.x.y` channel pinned in Verus's `rust-toolchain.toml`.
fn rust_toolchain(toml: &str) -> Result<String> {
    re::find(r"1\.\d+\.\d+", toml)?
        .map(String::from)
        .context("no 1.x.y channel in Verus's rust-toolchain.toml")
}

/// The `4.x.y` Z3 version pinned in Verus's `get-z3.sh`.
fn z3_version(script: &str) -> Result<String> {
    re::find(r"4\.\d+\.\d+", script)?
        .map(String::from)
        .context("no 4.x.y Z3 version in Verus's get-z3.sh")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_pinned_rust_toolchain() {
        let toml = "[toolchain]\nchannel = \"1.96.0\"\ncomponents = [ \"rustc\" ]\n";
        assert_eq!(rust_toolchain(toml).unwrap(), "1.96.0");
        assert!(rust_toolchain("[toolchain]\nchannel = \"nightly\"\n").is_err());
    }

    #[test]
    fn reads_the_pinned_z3_version() {
        let script = "#! /bin/bash\nz3_version=\"4.12.5\"\n";
        assert_eq!(z3_version(script).unwrap(), "4.12.5");
        assert!(z3_version("z3_version=latest").is_err());
    }

    #[test]
    fn discovers_every_model_in_the_repository() {
        let dir = ws::root().join("verus");
        let models = models(&dir).unwrap();
        let names: Vec<String> = models
            .iter()
            .map(|m| m.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        // Spot-check models from different ADRs; every one must be found.
        for expected in [
            "omoplata_algebra_model.rs",
            "omoplata_resolve_model.rs",
            "omoplata_landing_queue_model.rs",
            "omoplata_pack_codec_model.rs",
        ] {
            assert!(names.iter().any(|n| n == expected), "missing {expected}");
        }
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "models are checked in a stable order");
        // Every model file in verus/ is checked.
        let all_rs = fs::glob(dir.join("*_model.rs").to_str().unwrap()).unwrap();
        assert_eq!(models.len(), all_rs.len());
    }

    #[test]
    fn discovers_nothing_in_an_empty_dir() {
        let dir = fs::temp_dir().unwrap();
        assert_eq!(models(dir.path()).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn relative_src_is_made_absolute_from_the_root() {
        let dir = Src {
            src: Some(PathBuf::from("../verus-src")),
        }
        .dir();
        assert!(dir.is_absolute());
        assert_eq!(dir, ws::root().join("../verus-src"));
    }

    #[test]
    fn src_defaults_outside_the_workspace() {
        // VERUS_SRC is not set in the test environment.
        if std::env::var_os("VERUS_SRC").is_none() {
            assert_eq!(Src { src: None }.dir(), default_src());
        }
        assert!(!default_src().starts_with(ws::root()));
        let explicit = ws::root().join("verus-elsewhere");
        assert_eq!(
            Src {
                src: Some(explicit.clone())
            }
            .dir(),
            explicit
        );
    }
}
