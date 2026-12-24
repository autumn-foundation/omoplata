//! Random work on `omo` repositories, judged by a model.
//!
//! Each case is a random list of steps by two agents: edits, stacks, landings,
//! conflicts, undo, garbage collection, trips to git and commands killed part
//! way. [`world::World`] runs it with a real `omo` and compares every result
//! with [`model`]. A failing case is shrunk to the steps that matter and saved
//! with the command that replays it.

mod case;
mod model;
mod world;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use smop::prelude::*;

use self::case::{Step, Verb};
use self::world::{Broken, Did, Stop, World};
use crate::findings::{self, Finding};
use crate::ws;

/// How long one failing case may be shrunk.
const SHRINKING: Duration = Duration::from_secs(120);
/// How often a case that depends on timing is tried before it counts as passing.
const TIMED_TRIES: usize = 5;

#[derive(Debug, Args)]
pub struct Options {
    /// Test this `omo` binary instead of building one.
    #[arg(long)]
    omo: Option<PathBuf>,
    /// Start no new case after this many minutes.
    #[arg(long, default_value_t = 1.0)]
    minutes: f64,
    /// The seed of the first case; the next ones count up. Default: the time.
    #[arg(long)]
    seed: Option<u64>,
    /// Run at most this many cases.
    #[arg(long)]
    cases: Option<u64>,
    /// Steps in each case.
    #[arg(long, default_value_t = 40)]
    steps: usize,
    /// Cases to run at the same time. Default: one per processor.
    #[arg(long)]
    jobs: Option<usize>,
    /// Run this saved case instead of random ones, and print what it does.
    #[arg(long, value_name = "FILE")]
    replay: Option<PathBuf>,
    /// Where to write findings. Default: `target/findings`.
    #[arg(long, value_name = "DIR")]
    findings: Option<PathBuf>,
}

pub fn run(options: &Options) -> Result<()> {
    ensure!(
        cfg!(unix),
        "fuzz needs a filesystem with executable bits and symlinks"
    );
    let omo = ws::omo_or_build(options.omo.as_deref(), ws::build_checked_omo)?;
    if let Some(file) = &options.replay {
        return replay(&omo, file);
    }
    let seed = options.seed.unwrap_or_else(|| {
        std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |since| since.as_secs())
    });
    let jobs = options.jobs.unwrap_or_else(|| {
        std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
    });
    println!("== fuzz: seed {seed}, {jobs} at a time ==");
    let tally = explore(&omo, options, seed, jobs)?;
    tally.print();

    let dir = options
        .findings
        .clone()
        .unwrap_or_else(findings::default_dir);
    for finding in tally.found.values() {
        let path = finding.save(&dir)?;
        println!("✗ {}\n  {}", finding.title, path.display());
    }
    ensure!(
        tally.found.is_empty(),
        "{} finding(s) in {} cases",
        tally.found.len(),
        tally.cases
    );
    println!("✓ fuzz: {} cases agree with the model", tally.cases);
    Ok(())
}

/// What a run did.
#[derive(Default)]
struct Tally {
    cases: u64,
    /// How often each verb ran and was skipped. A verb that never runs tests
    /// nothing.
    verbs: BTreeMap<Verb, (&'static str, u64, u64)>,
    /// The smallest case seen of each kind.
    found: BTreeMap<String, Finding>,
}

impl Tally {
    fn count(&mut self, steps: &[Step], did: &[Did]) {
        self.cases += 1;
        for (step, did) in steps.iter().zip(did) {
            let entry = self
                .verbs
                .entry(step.verb)
                .or_insert_with(|| (step.name(), 0, 0));
            match did {
                Did::Ran => entry.1 += 1,
                Did::Skipped => entry.2 += 1,
            }
        }
    }

    fn print(&self) {
        println!("{:<10} {:>8} {:>8}", "step", "ran", "skipped");
        for (name, ran, skipped) in self.verbs.values() {
            println!("{name:<10} {ran:>8} {skipped:>8}");
        }
    }
}

/// Run cases on `jobs` threads until the time or the number of cases is up.
fn explore(omo: &Path, options: &Options, seed: u64, jobs: usize) -> Result<Tally> {
    let started = Instant::now();
    let limit = Duration::try_from_secs_f64(options.minutes * 60.0).context("bad --minutes")?;
    let next = AtomicU64::new(0);
    let tally = Mutex::new(Tally::default());
    let locked = || tally.lock().unwrap_or_else(PoisonError::into_inner);

    let worker = || -> Result<()> {
        while started.elapsed() < limit {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if options.cases.is_some_and(|cases| index >= cases) {
                break;
            }
            let seed = seed.wrapping_add(index);
            let steps = case::generate(seed, options.steps);
            let run = run_case(omo, &steps)?;
            locked().count(&steps, &run.did);
            let Some(broken) = run.broken else { continue };
            if locked().found.contains_key(&broken.kind) {
                continue;
            }
            println!("seed {seed}: {}; shrinking", broken.kind);
            let kind = broken.kind.clone();
            let failure = Failure {
                steps,
                broken,
                transcript: run.transcript,
            };
            let failure = shrink(failure, |steps| fails_with(omo, steps, &kind))?;
            locked()
                .found
                .insert(kind, failure.finding(seed, options.steps));
        }
        Ok(())
    };
    // Collected so that every thread starts before the first is waited for.
    #[allow(clippy::needless_collect)]
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..jobs.max(1)).map(|_| scope.spawn(worker)).collect();
        workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .unwrap_or_else(|_| Err(anyhow!("a fuzz worker panicked")))
        })
    })?;
    Ok(tally.into_inner().unwrap_or_else(PoisonError::into_inner))
}

/// The run of one case.
struct CaseRun {
    did: Vec<Did>,
    broken: Option<Broken>,
    transcript: String,
}

fn run_case(omo: &Path, steps: &[Step]) -> Result<CaseRun> {
    let dir = fs::temp_dir()?;
    let mut did = Vec::new();
    let mut transcript = String::new();
    let mut attempt = || -> std::result::Result<(), Stop> {
        let mut world = World::new(dir.path(), omo)?;
        let result = steps
            .iter()
            .try_for_each(|step| {
                did.push(world.step(step)?);
                Ok(())
            })
            .and_then(|()| world.finish());
        transcript = world.transcript();
        result
    };
    let broken = match attempt() {
        Ok(()) => None,
        Err(Stop::Broken(broken)) => Some(broken),
        Err(Stop::Harness(err)) => {
            return Err(err.context(format!("the harness failed on\n{}", case::render(steps))))
        }
    };
    Ok(CaseRun {
        did,
        broken,
        transcript,
    })
}

/// A failing case.
struct Failure {
    steps: Vec<Step>,
    broken: Broken,
    transcript: String,
}

impl Failure {
    fn finding(&self, seed: u64, len: usize) -> Finding {
        let body = format!(
            "`cargo xtask fuzz` found a case where `omo` and the model disagree.\n\n\
             ```\n{}\n```\n\n\
             Save these steps as `case.txt` and run \
             `cargo xtask fuzz --replay case.txt`:\n\n\
             ```\n{}```\n\n\
             The whole case, before shrinking: \
             `cargo xtask fuzz --seed {seed} --cases 1 --steps {len}`.\n\n\
             The commands it ran:\n\n```sh\n{}```\n",
            self.broken.detail.trim_end(),
            case::render(&self.steps),
            self.transcript,
        );
        Finding {
            title: format!("Fuzz: {}", self.broken.kind),
            body,
        }
    }
}

/// Drop steps for as long as the case still breaks the same promise: first in
/// large runs, then one by one.
fn shrink(
    mut best: Failure,
    mut fails: impl FnMut(Vec<Step>) -> Result<Option<Failure>>,
) -> Result<Failure> {
    let started = Instant::now();
    let mut size = best.steps.len().div_ceil(2);
    loop {
        let mut smaller = false;
        let mut at = 0;
        while at < best.steps.len() {
            if started.elapsed() > SHRINKING {
                return Ok(best);
            }
            let mut steps = best.steps.clone();
            steps.drain(at..(at + size).min(steps.len()));
            if let Some(failure) = fails(steps)? {
                best = failure;
                smaller = true;
            } else {
                at += size;
            }
        }
        if size == 1 && !smaller {
            return Ok(best);
        }
        size = size.div_ceil(2);
    }
}

/// Run `steps`, and return the failure if it is of `kind`.
fn fails_with(omo: &Path, steps: Vec<Step>, kind: &str) -> Result<Option<Failure>> {
    for _ in 0..tries(&steps) {
        let run = run_case(omo, &steps)?;
        if let Some(broken) = run.broken.filter(|broken| broken.kind == kind) {
            return Ok(Some(Failure {
                steps,
                broken,
                transcript: run.transcript,
            }));
        }
    }
    Ok(None)
}

/// Races and kills depend on timing, so one run without a failure proves little.
fn tries(steps: &[Step]) -> usize {
    let timed = |step: &Step| matches!(step.verb, Verb::Race | Verb::Kill);
    if steps.iter().any(timed) {
        TIMED_TRIES
    } else {
        1
    }
}

fn replay(omo: &Path, file: &Path) -> Result<()> {
    let steps = case::parse(&fs::read_string(file)?)?;
    for _ in 0..tries(&steps) {
        let run = run_case(omo, &steps)?;
        if let Some(broken) = run.broken {
            print!("{}", run.transcript);
            bail!("{}\n{}", broken.kind, broken.detail);
        }
    }
    println!("✓ fuzz: the case passes ({} steps)", steps.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(steps: Vec<Step>) -> Failure {
        Failure {
            steps,
            broken: Broken {
                kind: "trunk has the wrong files".into(),
                detail: "a.txt\n".into(),
            },
            transcript: "omo land s\n".into(),
        }
    }

    #[test]
    fn a_case_shrinks_to_the_steps_that_matter() {
        // Fails as long as an undo comes somewhere after a landing.
        let fails = |steps: &[Step]| {
            let land = steps.iter().position(|s| s.verb == Verb::Land);
            let undo = steps.iter().rposition(|s| s.verb == Verb::Undo);
            matches!((land, undo), (Some(land), Some(undo)) if land < undo)
        };
        let steps = case::generate(3, 200);
        assert!(fails(&steps));
        let small = shrink(failure(steps), |steps| {
            Ok(fails(&steps).then(|| failure(steps)))
        })
        .unwrap();
        let verbs: Vec<Verb> = small.steps.iter().map(|s| s.verb).collect();
        assert_eq!(verbs, [Verb::Land, Verb::Undo]);
    }

    #[test]
    fn a_finding_holds_the_case_and_names_the_promise() {
        let steps = case::generate(5, 6);
        let finding = failure(steps.clone()).finding(5, 40);
        assert_eq!(finding.title, "Fuzz: trunk has the wrong files");
        assert!(finding.body.contains(&case::render(&steps)));
        assert!(finding.body.contains("--seed 5 --cases 1 --steps 40"));
    }

    #[test]
    fn cases_that_depend_on_timing_are_tried_again() {
        let only = |text| case::parse(text).unwrap();
        assert_eq!(tries(&only("gc")), 1);
        assert_eq!(tries(&only("gc\nrace")), TIMED_TRIES);
    }
}
