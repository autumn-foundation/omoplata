//! `cargo xtask`: every CI step for omoplata as a local command.
//!
//! Each GitHub Actions job is a thin wrapper around one task here, so a CI
//! failure reproduces with the same command on a laptop. The scripting is
//! written with [`smop`]. Run `cargo xtask --help` for the task list, and see
//! `xtask/README.md` for which CI job calls which task.

#![warn(clippy::pedantic, clippy::nursery)]

mod check;
mod dist;
mod dogfood;
mod edge;
mod findings;
mod fuzz;
mod git;
mod mergiraf;
mod round_trip;
mod validate;
mod verus;
mod ws;

use std::path::PathBuf;

use smop::prelude::*;

/// Repository automation for omoplata.
#[derive(Debug, Parser)]
#[command(name = "cargo xtask", bin_name = "cargo xtask")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// The `build` CI job: `fmt`, then `clippy`, then `test`.
    Ci {
        /// Lint without `--all-features` (the `fastembed` feature downloads
        /// ONNX Runtime at build time, which some networks block).
        #[arg(long)]
        no_all_features: bool,
    },
    /// Check formatting (`cargo fmt --all -- --check`).
    Fmt {
        /// Rewrite files instead of only checking them.
        #[arg(long)]
        fix: bool,
    },
    /// Lint every target with warnings as errors.
    Clippy {
        /// Lint without `--all-features`.
        #[arg(long)]
        no_all_features: bool,
    },
    /// Run the whole test suite (`cargo test --all`).
    Test,
    /// Measure test coverage with cargo-llvm-cov.
    Coverage {
        /// Fail when line coverage is below this percentage.
        #[arg(long)]
        fail_under: Option<u8>,
        /// Also write an LCOV report to this path.
        #[arg(long)]
        lcov: Option<PathBuf>,
    },
    /// P9 dynamic validation: both sides of `omo merge-file --validate`.
    Validate,
    /// Import, edit, land and bridge this repository's `HEAD` with `omo`, and
    /// compare every result with git.
    Dogfood {
        /// Test this `omo` binary instead of building one.
        #[arg(long)]
        omo: Option<PathBuf>,
        /// The git repository whose `HEAD` to use. Needed in an omo workspace,
        /// which has no `.git`.
        #[arg(long)]
        git: Option<PathBuf>,
    },
    /// Do random work with `omo` and compare every result with a model.
    Fuzz(fuzz::Options),
    /// Take real repositories from git to `omo` and back, and compare each step
    /// with git.
    RoundTrip(round_trip::Options),
    /// File each finding of `fuzz` and `round-trip` as a GitHub issue, or as a
    /// comment if one is open already (needs `gh` and `GH_TOKEN`).
    ReportFindings {
        /// Where the findings are. Default: `target/findings`.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Print the issues instead of filing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run the Mergiraf-guarded tests with the pinned Mergiraf on PATH.
    Mergiraf {
        /// Install the pinned Mergiraf with `cargo install` when it is missing
        /// or the wrong version.
        #[arg(long)]
        install: bool,
    },
    /// Build Verus and machine-check the models in `verus/`.
    Verus {
        #[command(subcommand)]
        step: verus::Step,
    },
    /// Build a release `omo` for one target, smoke-test it and package it.
    Dist {
        /// The target triple, such as `x86_64-unknown-linux-musl`.
        #[arg(long)]
        target: String,
        /// The directory the archive is written to.
        #[arg(long, default_value = "dist")]
        out: PathBuf,
        /// Install missing system build dependencies (musl-tools via
        /// `sudo apt-get`) instead of failing.
        #[arg(long)]
        install_deps: bool,
    },
    /// Steps of the rolling `edge` prerelease (ADR-0019).
    Edge {
        #[command(subcommand)]
        step: edge::Step,
    },
}

fn main() {
    script::main(|| {
        let cli = Cli::parse();
        ws::enter_root()?;
        run(cli.task)
    })
}

fn run(task: Task) -> Result<()> {
    match task {
        Task::Ci { no_all_features } => check::ci(!no_all_features),
        Task::Fmt { fix } => check::fmt(fix),
        Task::Clippy { no_all_features } => check::clippy(!no_all_features),
        Task::Test => check::test(),
        Task::Coverage { fail_under, lcov } => check::coverage(fail_under, lcov.as_deref()),
        Task::Validate => validate::run(),
        Task::Dogfood { omo, git } => dogfood::run(omo.as_deref(), git.as_deref()),
        Task::Fuzz(options) => fuzz::run(&options),
        Task::RoundTrip(options) => round_trip::run(&options),
        Task::ReportFindings { dir, dry_run } => {
            findings::report(&dir.unwrap_or_else(findings::default_dir), dry_run)
        }
        Task::Mergiraf { install } => mergiraf::run(install),
        Task::Verus { step } => verus::run(step),
        Task::Dist {
            target,
            out,
            install_deps,
        } => dist::run(&target, &out, install_deps),
        Task::Edge { step } => edge::run(step),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_consistent() {
        use smop::prelude::clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_every_ci_entry_point() {
        // The exact command lines the workflows run must keep parsing.
        for line in [
            "cargo-xtask ci",
            "cargo-xtask coverage --fail-under 80",
            "cargo-xtask validate",
            "cargo-xtask dogfood",
            "cargo-xtask dogfood --omo target/release/omo",
            "cargo-xtask dogfood --git ../omoplata",
            "cargo-xtask fuzz --minutes 45",
            "cargo-xtask fuzz --minutes 2 --seed 1",
            "cargo-xtask fuzz --replay case.txt",
            "cargo-xtask round-trip",
            "cargo-xtask round-trip --repo https://localhost/r.git --at abc --commits 9",
            "cargo-xtask report-findings",
            "cargo-xtask mergiraf --install",
            "cargo-xtask verus all",
            "cargo-xtask dist --target x86_64-pc-windows-msvc",
            "cargo-xtask dist --install-deps --target x86_64-unknown-linux-musl",
            "cargo-xtask edge checksums",
            "cargo-xtask edge publish",
        ] {
            let args = line.split_whitespace();
            assert!(Cli::try_parse_from(args).is_ok(), "{line} must parse");
        }
    }

    #[test]
    fn rejects_an_unknown_task() {
        assert!(Cli::try_parse_from(["cargo-xtask", "deploy"]).is_err());
    }
}
