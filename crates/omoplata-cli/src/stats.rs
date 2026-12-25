//! `omo stats` and `omo verify`: measuring the daily-use trial (ADR-0036).
//!
//! The journal and its counting rules are in [`omoplata_work::stats`]. This
//! module holds what writes to it from the other commands, and the commands that
//! read it.
//!
//! Recording never fails a command: the work matters more than its measurement,
//! so a journal that cannot be written is a note on stderr.

use std::path::{Path, PathBuf};

use clap::{Subcommand, ValueEnum};
use omoplata_drivers::TermMerge;
use omoplata_git::{
    missing_objects, verify_repo, GitError, GitObjectSource, GitOid, TreeComparison,
};
use omoplata_store::{ObjectId, Repository, StoreError};
use omoplata_work::stats::{
    append, date_of, event_key, start_of_date, stats_path, tally, Event, Flag, FlagEvent, Incident,
    Journal, MergeEvent, Tally, Target, Tier, Verdict, FLAG_TARGET, MERGE_TARGET, TRIAL_DAYS,
};
use omoplata_work::{check_store, TreeFile, WorkError};
use serde::Serialize;

use crate::git_bridge::BridgeState;
use crate::report::print_json;
use crate::tree_merge::ConflictKind;
use crate::{exit, resolve};

const DAY: u64 = 24 * 60 * 60;

/// `omo stats …` subcommands.
#[derive(Debug, Subcommand)]
pub(crate) enum StatsCommand {
    /// List duplicate flags to judge, in an order that makes the first ones a
    /// fair sample.
    Flags {
        /// Include flags that already have a verdict.
        #[arg(long)]
        all: bool,
        /// How many to list.
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Say whether a duplicate flag was right.
    Judge {
        /// The flag's id, or the start of it.
        flag: String,
        /// `correct` if both changes do the same job, so that one should have
        /// reused or dropped its version.
        verdict: FlagVerdict,
    },
    /// Report damage that omo did not notice by itself, such as an edit missing
    /// after a landing.
    Incident {
        /// What happened.
        what: String,
        /// Git work that omo could not do, with nothing lost or altered.
        #[arg(long)]
        interop: bool,
    },
    /// Stop counting an incident that turned out not to be omo's doing.
    Dismiss {
        /// The incident's id, or the start of it.
        incident: String,
        /// Why it does not count. It stays in the report.
        #[arg(long)]
        reason: String,
    },
}

/// What a person says about a duplicate flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum FlagVerdict {
    /// The two definitions do the same job.
    Correct,
    /// They do not.
    Wrong,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Append `events` to `repo`'s journal, or say on stderr that it failed.
fn record(repo: &Repository, events: &[Event]) {
    if let Err(e) = append(&stats_path(repo), now(), events) {
        eprintln!("note: not recorded for `omo stats`: {e}");
    }
}

/// The three versions a merge started from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sides<'a> {
    pub(crate) base: Option<&'a TreeFile>,
    pub(crate) ours: Option<&'a TreeFile>,
    pub(crate) theirs: Option<&'a TreeFile>,
}

impl Sides<'_> {
    fn key(&self, path: &str) -> String {
        let side = |file: Option<&TreeFile>| {
            file.map_or_else(String::new, |f| format!("{} {}", f.kind.as_str(), f.id))
        };
        event_key(&[path, &side(self.base), &side(self.ours), &side(self.theirs)])
    }
}

/// Record a merge that went through the kernel's gate. `line_conflicts` is how
/// many conflicts a plain line merge of the same versions has.
pub(crate) fn record_merge(
    repo: &Repository,
    path: &str,
    sides: Sides<'_>,
    line_conflicts: usize,
    merge: &TermMerge,
) {
    let event = MergeEvent {
        key: sides.key(path),
        path: path.to_owned(),
        line_conflicts: line_conflicts as u64,
        conflicts: merge.fresh as u64,
        driver: merge.proposer.to_owned(),
        reason: None,
    };
    record(repo, &[Event::Merge(event)]);
}

/// Record that both sides changed `path` in ways nothing can merge. Git stops at
/// these too.
pub(crate) fn record_unmergeable(
    repo: &Repository,
    path: &str,
    sides: Sides<'_>,
    kind: &ConflictKind,
) {
    let event = MergeEvent {
        key: sides.key(path),
        path: path.to_owned(),
        line_conflicts: 1,
        conflicts: 1,
        driver: "none".to_owned(),
        reason: Some(kind.as_str().to_owned()),
    };
    record(repo, &[Event::Merge(event)]);
}

/// Record the duplicate flags that `omo dup` is about to show. One that was
/// shown before does not count again.
pub(crate) fn record_flags(repo: &Repository, flags: &[FlagEvent]) {
    let events: Vec<Event> = flags.iter().cloned().map(Event::Flag).collect();
    record(repo, &events);
}

/// Record a check that passed, if there was anything to check.
fn passed(repo: &Repository, what: &str, items: u64) {
    if items > 0 {
        let what = what.to_owned();
        record(repo, &[Event::Check { what, items }]);
    }
}

fn incident(what: String, corruption: bool) -> Event {
    Event::Incident {
        id: event_key(&["incident", &what]),
        what,
        corruption,
    }
}

/// What an error says about omo itself: `Some(true)` if content was damaged,
/// `Some(false)` if git work failed with nothing damaged, `None` for a mistake in
/// how the command was used, a refusal, or a full disk.
fn classify(error: &anyhow::Error) -> Option<bool> {
    fn store(e: &StoreError) -> Option<bool> {
        matches!(e, StoreError::Integrity(_) | StoreError::CorruptPack { .. }).then_some(true)
    }
    fn git(e: &GitError) -> Option<bool> {
        match e {
            GitError::Roundtrip(_) | GitError::OidMismatch { .. } => Some(true),
            GitError::Store(e) => store(e),
            GitError::Decode(_)
            | GitError::BadLoosePath(_)
            | GitError::UnsupportedMode(_)
            | GitError::MissingObject(_)
            | GitError::MissingParent { .. }
            | GitError::Pack(_)
            | GitError::BadRef { .. }
            | GitError::Zlib(_)
            | GitError::WireProto(_)
            | GitError::Wire(_)
            | GitError::Object(_) => Some(false),
            GitError::RefMoved { .. }
            | GitError::CheckedOutBranch(_)
            | GitError::MalformedOid(_)
            | GitError::NotARepository(_)
            | GitError::EmptyRepository(_)
            | GitError::Io { .. } => None,
        }
    }
    error.chain().find_map(|cause| {
        if let Some(e) = cause.downcast_ref::<StoreError>() {
            store(e)
        } else if let Some(e) = cause.downcast_ref::<GitError>() {
            git(e)
        } else {
            match cause.downcast_ref::<WorkError>()? {
                WorkError::Store(e) => store(e),
                // A file of omo's own that it can no longer read.
                WorkError::Decode(_) => Some(true),
                _ => None,
            }
        }
    })
}

/// Record a failed command in the journal of the repository at `root`, if there
/// is one and the failure says something about omo.
pub(crate) fn record_error(root: &Path, error: &anyhow::Error) {
    let Some(corruption) = classify(error) else {
        return;
    };
    if let Ok(repo) = Repository::open(root) {
        record(&repo, &[incident(format!("{error:#}"), corruption)]);
    }
}

/// Record what `omo git verify` or `omo git export` found out about the round
/// trip, in the repository of the current directory, if it is one.
pub(crate) fn record_round_trip(result: Result<usize, String>) {
    if let Ok(repo) = resolve(None).and_then(|root| Ok(Repository::open(root)?)) {
        match result {
            Ok(objects) => passed(&repo, "git round trip", objects as u64),
            Err(what) => record(&repo, &[incident(what, true)]),
        }
    }
}

/// Check that git commits hold exactly the omo trees they stand for, and record
/// the result as check `what`.
///
/// # Errors
/// If an object cannot be read, or, once recorded, if a commit differs.
pub(crate) fn check_commits(
    repo: &Repository,
    what: &str,
    pairs: impl IntoIterator<Item = (GitOid, ObjectId)>,
    mut get: impl FnMut(GitOid) -> Result<Option<omoplata_git::GitObject>, GitError>,
) -> anyhow::Result<u64> {
    let mut comparison = TreeComparison::default();
    let mut found = Vec::new();
    for (commit, tree) in pairs {
        let git_tree = match get(commit)? {
            Some(omoplata_git::GitObject::Commit(c)) => c.tree,
            _ => {
                found.push(format!("git commit {} is missing", commit.hex()));
                continue;
            }
        };
        comparison.compare(repo, &tree, git_tree, &mut get)?;
        for difference in comparison.differences.drain(..) {
            found.push(format!(
                "git commit {} is not what omo has: {difference}",
                commit.hex()
            ));
        }
    }
    if found.is_empty() {
        passed(repo, what, comparison.compared);
        return Ok(comparison.compared);
    }
    let events: Vec<Event> = found.iter().cloned().map(|w| incident(w, true)).collect();
    record(repo, &events);
    anyhow::bail!("corruption in {what}:\n  {}", found.join("\n  "))
}

/// `omo verify [--git <dir>]` — look for damage.
pub(crate) fn cmd_verify(repo: Option<PathBuf>, git: Option<&Path>) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let mut code = exit::OK;
    let store = check_store(&repo)?;
    if store.problems.is_empty() {
        passed(&repo, "store", store.objects);
        println!("store:  {} object(s) read, all intact", store.objects);
    } else {
        for problem in &store.problems {
            println!("store:  {problem}");
        }
        let events: Vec<Event> = store
            .problems
            .into_iter()
            .map(|p| incident(p, true))
            .collect();
        record(&repo, &events);
        code = 1;
    }
    if let Some(git) = git {
        if let Err(e) = verify_git(&repo, git) {
            // Damage is this command's finding; anything else is its failure.
            if classify(&e) == Some(true) || is_unreadable(&e) {
                record(&repo, &[incident(format!("{e:#}"), true)]);
            } else if !e.is::<Differs>() {
                return Err(e);
            }
            println!("git:    {e:#}");
            code = 1;
        }
    }
    println!("verify: {}", if code == exit::OK { "PASS" } else { "FAIL" });
    Ok(code)
}

/// Whether git's stored bytes are broken. Met on import, that is a source omo
/// could not read; in the repository omo bridges to, it is damage.
fn is_unreadable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<GitError>(),
            Some(GitError::Zlib(_) | GitError::Pack(_))
        )
    })
}

/// The git repository lost an object, or a bridged commit differs from what
/// landed. Already recorded when raised.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Differs(String);

fn verify_git(repo: &Repository, git: &Path) -> anyhow::Result<()> {
    let git_dir = omoplata_git::resolve_git_dir(git)?;
    let objects = verify_repo(&git_dir)?.total();
    match missing_objects(&git_dir)?.as_deref() {
        Some([]) => {}
        Some(missing @ [first, ..]) => {
            let what = format!(
                "{} git object(s) missing, first {}, needed by {}",
                missing.len(),
                first.oid.hex(),
                first.needed_by
            );
            record(repo, &[incident(what.clone(), true)]);
            return Err(Differs(what).into());
        }
        None => println!(
            "git:    a partial clone, or one that borrows objects: not checked for missing ones"
        ),
    }
    passed(repo, "git round trip", objects as u64);
    println!("git:    {objects} object(s) round-trip");
    let mut src = GitObjectSource::new(&git_dir);
    for state in BridgeState::all(repo)? {
        let Some((commit, tree)) = state.agreement()? else {
            continue;
        };
        // No ref needs it, or it would have been missed above: this is a clone
        // that never got the branch.
        if !src.contains(commit)? {
            println!(
                "git:    {} was last bridged as {}, which is not in this repository",
                state.queue,
                &commit.hex()[..7]
            );
            continue;
        }
        let paths =
            check_commits(repo, "bridge", [(commit, tree)], |id| src.get(id)).map_err(|e| {
                if classify(&e).is_some() {
                    e
                } else {
                    Differs(format!("{e:#}")).into()
                }
            })?;
        println!(
            "git:    {} at {} holds what landed ({paths} path(s))",
            state.queue,
            &commit.hex()[..7]
        );
    }
    Ok(())
}

/// Options shared by `omo stats` and its subcommands.
#[derive(Debug, clap::Args)]
pub(crate) struct StatsArgs {
    #[command(subcommand)]
    action: Option<StatsCommand>,
    /// Count from this UTC date (`2026-12-26`) or this long ago (`7d`).
    /// Defaults to the first thing recorded.
    #[arg(long, value_parser = parse_since)]
    since: Option<Since>,
    /// Add the journal of another clone: its directory, or a copy of its
    /// `.omoplata/stats.jsonl`. What both recorded counts once. Repeatable.
    #[arg(long, global = true, value_name = "PATH")]
    also: Vec<PathBuf>,
    /// Print JSON.
    #[arg(long, global = true)]
    json: bool,
    /// Path to the repository root (defaults to current working directory).
    #[arg(long, global = true)]
    repo: Option<PathBuf>,
}

/// The start of the counted period.
#[derive(Debug, Clone, Copy)]
enum Since {
    Time(u64),
    Ago(std::time::Duration),
}

fn parse_since(text: &str) -> Result<Since, String> {
    if let Some(at) = start_of_date(text) {
        return Ok(Since::Time(at));
    }
    crate::parse_grace(text)
        .map(Since::Ago)
        .map_err(|_| format!("`{text}` is not a date like 2026-12-26 or an age like 7d"))
}

/// The journal of `repo` joined with those in `also`.
fn journals(repo: &Repository, also: &[PathBuf]) -> anyhow::Result<Journal> {
    let mut all = Journal::load(&stats_path(repo))?;
    for path in also {
        let file = if path.is_dir() {
            stats_path(&Repository::open(path)?)
        } else {
            path.clone()
        };
        // Here a missing file is a typing mistake, not a quiet repository.
        anyhow::ensure!(file.is_file(), "no journal at {}", file.display());
        all.join(Journal::load(&file)?);
    }
    Ok(all)
}

/// The one id in `ids` that starts with `prefix`.
fn pick<'a>(
    kind: &str,
    prefix: &str,
    ids: impl Iterator<Item = &'a str>,
) -> anyhow::Result<&'a str> {
    let found: Vec<&str> = ids
        .filter(|id| !prefix.is_empty() && id.starts_with(prefix))
        .collect();
    match found[..] {
        [id] => Ok(id),
        [] => anyhow::bail!("no {kind} {prefix:?}"),
        _ => anyhow::bail!(
            "{prefix:?} could be {} {kind}s; give more of the id",
            found.len()
        ),
    }
}

/// `omo stats …`
pub(crate) fn run(args: StatsArgs) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(args.repo)?)?;
    let journal = journals(&repo, &args.also)?;
    let everything = tally(&journal.records, 0);
    match args.action {
        None => {
            let now = now();
            let since = args.since.map(|since| match since {
                Since::Time(at) => at,
                Since::Ago(ago) => now.saturating_sub(ago.as_secs()),
            });
            let report = Report::new(&journal, since, now);
            if args.json {
                print_json(&report)?;
            } else {
                print!("{}", report.text());
            }
        }
        Some(StatsCommand::Flags { all, limit }) => {
            let flags: Vec<&Flag> = everything
                .flags
                .iter()
                .filter(|f| all || f.correct.is_none())
                .take(limit)
                .collect();
            if args.json {
                let flags: Vec<FlagJson<'_>> = flags.into_iter().map(FlagJson::new).collect();
                print_json(&flags)?;
            } else {
                print_flags(&flags);
            }
        }
        Some(StatsCommand::Judge { flag, verdict }) => {
            let ids = everything.flags.iter().map(|f| f.event.id.as_str());
            let flag = pick("flag", &flag, ids)?.to_owned();
            let correct = verdict == FlagVerdict::Correct;
            println!(
                "flag {} is {}",
                short(&flag),
                if correct { "correct" } else { "wrong" }
            );
            append(
                &stats_path(&repo),
                now(),
                &[Event::Judged { flag, correct }],
            )?;
        }
        Some(StatsCommand::Incident { what, interop }) => {
            let event = incident(what, !interop);
            append(&stats_path(&repo), now(), std::slice::from_ref(&event))?;
            if let Event::Incident { id, .. } = &event {
                println!("incident {} recorded", short(id));
            }
        }
        Some(StatsCommand::Dismiss { incident, reason }) => {
            anyhow::ensure!(!reason.trim().is_empty(), "say why with --reason");
            let ids = everything.incidents.iter().map(|i| i.id.as_str());
            let incident = pick("incident", &incident, ids)?.to_owned();
            println!("incident {} no longer counts", short(&incident));
            append(
                &stats_path(&repo),
                now(),
                &[Event::Dismissed { incident, reason }],
            )?;
        }
    }
    Ok(exit::OK)
}

/// The part of an id that is shown. [`pick`] takes any unique start.
pub(crate) fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn print_flags(flags: &[&Flag]) {
    if flags.is_empty() {
        println!("no duplicate flags to judge");
        return;
    }
    for flag in flags {
        let verdict = match flag.correct {
            Some(true) => "  (correct)",
            Some(false) => "  (wrong)",
            None => "",
        };
        println!(
            "{}  {:.2}  {} ~ {}{verdict}",
            short(&flag.event.id),
            flag.event.score,
            flag.event.left,
            flag.event.right
        );
    }
    println!("judge each with `omo stats judge <id> correct|wrong`");
}

/// A flag in `omo stats flags --json`.
#[derive(Debug, Serialize)]
struct FlagJson<'a> {
    #[serde(flatten)]
    event: &'a FlagEvent,
    at: u64,
    correct: Option<bool>,
}

impl<'a> FlagJson<'a> {
    fn new(flag: &'a Flag) -> Self {
        Self {
            event: &flag.event,
            at: flag.at,
            correct: flag.correct,
        }
    }
}

/// A share of a total and where it stands.
#[derive(Debug, Serialize)]
struct Share {
    good: u64,
    total: u64,
    verdict: Verdict,
}

/// `omo stats`, also as JSON.
#[derive(Debug, Serialize)]
struct Report {
    since: Option<String>,
    day: u64,
    trial_days: u64,
    conflicts_resolved: Share,
    files_resolved: (u64, u64),
    tier1_commutation: u64,
    tier2_structural: u64,
    tier3_conflict: u64,
    worse_than_line_merge: u64,
    flags_correct: Share,
    flags: u64,
    flags_per_week: f64,
    corruption: Verdict,
    checks: u64,
    check_days: u64,
    last_check: Option<String>,
    incidents: Vec<IncidentJson>,
    unreadable_lines: usize,
    /// `None` while the trial is running.
    verdict: Option<Verdict>,
}

#[derive(Debug, Serialize)]
struct IncidentJson {
    id: String,
    what: String,
    corruption: bool,
    last_seen: String,
    dismissed: Option<String>,
}

impl From<Incident> for IncidentJson {
    fn from(i: Incident) -> Self {
        Self {
            id: i.id,
            what: i.what,
            corruption: i.corruption,
            last_seen: date_of(i.at),
            dismissed: i.dismissed,
        }
    }
}

impl Report {
    fn new(journal: &Journal, since: Option<u64>, now: u64) -> Self {
        let t: Tally = tally(&journal.records, since.unwrap_or(0));
        let start = since.or(t.first);
        let days = start.map_or(0, |s| now.saturating_sub(s) / DAY);
        let flags = t.flags.len() as u64;
        let (resolved, conflicts) = t.conflicts_resolved();
        let (correct, judged) = t.flags_correct();
        Self {
            since: start.map(date_of),
            day: days + 1,
            trial_days: TRIAL_DAYS,
            conflicts_resolved: Share {
                good: resolved,
                total: conflicts,
                verdict: t.merge_verdict(),
            },
            files_resolved: t.files_resolved(),
            tier1_commutation: t.in_tier(Tier::Commutation),
            tier2_structural: t.in_tier(Tier::Structural),
            tier3_conflict: t.in_tier(Tier::Conflict),
            worse_than_line_merge: t.worse_than_lines(),
            flags_correct: Share {
                good: correct,
                total: judged,
                verdict: t.flag_verdict(),
            },
            flags,
            // A first week that is not over yet counts as a whole one.
            flags_per_week: flags as f64 * 7.0 / days.max(7) as f64,
            corruption: t.corruption_verdict(),
            checks: t.checks,
            check_days: t.check_days,
            last_check: t.last_check.map(date_of),
            verdict: t.verdict(days),
            incidents: t.incidents.into_iter().map(Into::into).collect(),
            unreadable_lines: journal.unreadable,
        }
    }

    fn text(&self) -> String {
        let mut out = Vec::new();
        match &self.since {
            Some(since) => out.push(format!(
                "Since {since} (day {} of {})",
                self.day, self.trial_days
            )),
            None => out.push("Nothing recorded yet".to_owned()),
        }

        let share = &self.conflicts_resolved;
        out.push(String::new());
        out.push(headline("Conflicts resolved automatically", share, ""));
        out.push(target(MERGE_TARGET));
        out.push(format!(
            "  tier 1, edits commute:      {} (git merges these too, so they are not counted)",
            self.tier1_commutation
        ));
        out.push(format!(
            "  tier 2, structural merge:   {}",
            self.tier2_structural
        ));
        out.push(format!(
            "  tier 3, left to a person:   {}",
            self.tier3_conflict
        ));
        if self.worse_than_line_merge > 0 {
            out.push(format!(
                "  git would have merged {} of the {} in tier 3",
                self.worse_than_line_merge, self.tier3_conflict
            ));
        }
        let (good, all) = self.files_resolved;
        out.push(format!(
            "  all files both sides edited: {}",
            fraction(good, all)
        ));

        out.push(String::new());
        let share = &self.flags_correct;
        out.push(headline(
            "Duplicate flags that are correct",
            share,
            " judged",
        ));
        out.push(target(FLAG_TARGET));
        out.push(format!(
            "  {} flag(s), {:.1} a week, {} not judged yet (see `omo stats flags`)",
            self.flags,
            self.flags_per_week,
            self.flags - share.total
        ));

        out.push(String::new());
        let open = |corruption: bool| {
            self.incidents
                .iter()
                .filter(move |i| i.corruption == corruption && i.dismissed.is_none())
        };
        out.push(format!(
            "Corruption: {} found [{}]",
            open(true).count(),
            word(self.corruption)
        ));
        out.push("  target: none, and stop at any".to_owned());
        out.push(self.last_check.as_ref().map_or_else(
            || "  never checked; run `omo verify --git <dir>` daily".to_owned(),
            |last| {
                format!(
                    "  {} check(s) passed on {} day(s), the last on {last}",
                    self.checks, self.check_days
                )
            },
        ));
        out.extend(open(true).map(line));

        out.push(String::new());
        out.push(format!("Interop failures: {}", open(false).count()));
        out.extend(open(false).map(line));

        let dismissed: Vec<&IncidentJson> = self
            .incidents
            .iter()
            .filter(|i| i.dismissed.is_some())
            .collect();
        if !dismissed.is_empty() {
            out.push(String::new());
            out.push(format!("Dismissed incidents: {}", dismissed.len()));
            for i in dismissed {
                out.push(line(i));
                out.push(format!(
                    "    because: {}",
                    i.dismissed.as_deref().unwrap_or_default()
                ));
            }
        }
        if self.unreadable_lines > 0 {
            out.push(String::new());
            out.push(format!(
                "{} journal line(s) could not be read and are not counted",
                self.unreadable_lines
            ));
        }

        out.push(String::new());
        out.push(
            match self.verdict {
                None => "Verdict: none yet, the trial is still running",
                Some(Verdict::Continue) => "Verdict: continue to the review layer",
                Some(Verdict::Between) => {
                    "Verdict: in between, so fix the weak spot and run the trial again"
                }
                Some(Verdict::Stop) => "Verdict: stop, and extract the merge kernel",
                Some(Verdict::NoData) => "Verdict: none, a target has no data",
            }
            .to_owned(),
        );
        out.push(String::new());
        out.join("\n")
    }
}

const fn word(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Continue => "continue",
        Verdict::Between => "in between",
        Verdict::Stop => "stop",
        Verdict::NoData => "no data",
    }
}

/// `good of all (n%)`. The percentage is rounded down, so it never shows a
/// target as reached when it is not.
fn fraction(good: u64, all: u64) -> String {
    match (good * 100).checked_div(all) {
        Some(percent) => format!("{good} of {all} ({percent}%)"),
        None => "none yet".to_owned(),
    }
}

fn headline(what: &str, share: &Share, unit: &str) -> String {
    let unit = if share.total == 0 { "" } else { unit };
    format!(
        "{what}: {}{unit} [{}]",
        fraction(share.good, share.total),
        word(share.verdict)
    )
}

fn target(t: Target) -> String {
    format!(
        "  target: continue at {}% or more, stop under {}%",
        t.go, t.stop
    )
}

fn line(i: &IncidentJson) -> String {
    format!(
        "  {}  {}  {}",
        short(&i.id),
        i.last_seen,
        i.what.replace('\n', " ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_damage_interop_failures_or_neither() {
        let id: ObjectId = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
        let damaged = || StoreError::Integrity(id.clone());
        let cases: Vec<(anyhow::Error, Option<bool>)> = vec![
            (damaged().into(), Some(true)),
            (WorkError::Store(damaged()).into(), Some(true)),
            (GitError::Store(damaged()).into(), Some(true)),
            (
                anyhow::Error::from(damaged()).context("while landing"),
                Some(true),
            ),
            (GitError::Roundtrip("x".into()).into(), Some(true)),
            (WorkError::Decode("x".into()).into(), Some(true)),
            (
                GitError::UnsupportedMode("160000".into()).into(),
                Some(false),
            ),
            (GitError::Wire("gone".into()).into(), Some(false)),
            (GitError::NotARepository("x".into()).into(), None),
            (StoreError::ObjectNotFound(id.clone()).into(), None),
            (WorkError::NothingToUndo.into(), None),
            (anyhow::anyhow!("a refusal"), None),
        ];
        for (error, want) in cases {
            assert_eq!(classify(&error), want, "{error:#}");
        }
    }

    #[test]
    fn percentages_round_down() {
        assert_eq!(fraction(699, 1000), "699 of 1000 (69%)");
        assert_eq!(fraction(0, 0), "none yet");
    }

    #[test]
    fn an_id_is_found_by_a_start_that_only_it_has() {
        let ids = || ["abc1", "abd2"].into_iter();
        assert_eq!(pick("flag", "abc", ids()).unwrap(), "abc1");
        for bad in ["ab", "x", ""] {
            assert!(pick("flag", bad, ids()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn since_takes_a_date_or_an_age() {
        assert!(matches!(parse_since("1970-01-02"), Ok(Since::Time(DAY))));
        assert!(matches!(parse_since("7d"), Ok(Since::Ago(d)) if d.as_secs() == 7 * DAY));
        assert!(parse_since("2026-02-30").is_err());
    }
}
