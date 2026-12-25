//! The **trial journal**: what `omo` did, recorded so the M3 targets can be
//! judged (design doc §9, ADR-0036).
//!
//! `.omoplata/stats.jsonl` holds one JSON [`Record`] a line, only ever appended.
//! It is evidence about past runs, not repository state: undoing a landing does
//! not take back that its merge conflicted, and `omo op expire` does not touch
//! it. That is why it is not part of the operation log.
//!
//! [`tally`] turns records into counts by these rules, modelled in
//! `verus/omoplata_stats_model.rs`:
//!
//! * **Z1** every counted merge is in exactly one tier, so resolved plus
//!   unresolved is the total;
//! * **Z2** recording the same merge or flag again changes no count. Commands
//!   recompute merges freely (a refused landing is tried again), so each has a
//!   key made of its inputs;
//! * **Z3** a flag has one verdict, the latest, and only judged flags enter the
//!   precision;
//! * **Z4** corruption that nobody dismissed always means [`Verdict::Stop`], and
//!   no corruption without a single check is [`Verdict::NoData`], not a pass;
//! * **Z5** a share is never both good enough to continue and bad enough to stop.

use std::collections::BTreeMap;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use omoplata_store::{Blob, Object, Repository};
use serde::{Deserialize, Serialize};

use crate::error::WorkError;

/// File name of the journal inside the control directory.
pub const STATS_FILE: &str = "stats.jsonl";

const DAY: u64 = 24 * 60 * 60;

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Seconds since the Unix epoch, supplied by the caller.
    pub at: u64,
    /// What happened.
    #[serde(flatten)]
    pub event: Event,
}

/// Something the trial counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Two sides changed one file differently.
    Merge(MergeEvent),
    /// `omo dup` flagged two definitions as the same work.
    Flag(FlagEvent),
    /// Someone said whether a flag was right.
    Judged {
        /// The flag's id.
        flag: String,
        /// Whether both sides really do the same job.
        correct: bool,
    },
    /// A check that would have found corruption passed.
    Check {
        /// What was checked, e.g. `store` or `bridge`.
        what: String,
        /// How many objects or paths it covered.
        items: u64,
    },
    /// Something went wrong.
    Incident {
        /// Identifies the problem, so that finding it twice counts once.
        id: String,
        /// What was found, in words.
        what: String,
        /// Whether content was lost or altered. `false` is an interop failure:
        /// git work that omo refused or could not finish, with nothing damaged.
        corruption: bool,
    },
    /// Someone looked at an incident and found it was not omo's doing.
    Dismissed {
        /// The incident's id.
        incident: String,
        /// Why.
        reason: String,
    },
}

/// A merge of one file that both sides changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeEvent {
    /// The path and its three versions, digested ([`event_key`]).
    pub key: String,
    /// The file's path.
    pub path: String,
    /// Conflicts a plain three-way line merge, which is what git does, has here.
    pub line_conflicts: u64,
    /// Conflicts omo's merge has.
    pub conflicts: u64,
    /// The driver that proposed the merge, or `none` if no merge was possible.
    pub driver: String,
    /// Why no merge was possible, e.g. `modify/delete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The tier of the merge pipeline (design doc §4) that settled a file.
///
/// Tier 0 never appears: it is work with nothing in common, so there is no file
/// both sides changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Tier {
    /// Tier 1: the edits commute, line by line. Git merges these too.
    Commutation,
    /// Tier 2: a line merge conflicts and a structural driver resolved it.
    Structural,
    /// Tier 3: left to a person.
    Conflict,
}

impl MergeEvent {
    /// The tier that settled the file.
    #[must_use]
    pub const fn tier(&self) -> Tier {
        if self.conflicts > 0 {
            Tier::Conflict
        } else if self.line_conflicts > 0 {
            Tier::Structural
        } else {
            Tier::Commutation
        }
    }
}

/// One side of a duplicate flag.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FlagSide {
    /// The change the definition is in.
    pub change: String,
    /// The file, relative to the workspace.
    pub path: String,
    /// The definition's qualified name.
    pub definition: String,
}

impl std::fmt::Display for FlagSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}:{}", self.change, self.path, self.definition)
    }
}

/// A pair of definitions flagged as duplicate work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlagEvent {
    /// Derived from the two sides, whichever order they come in.
    pub id: String,
    /// One side.
    pub left: FlagSide,
    /// The other side.
    pub right: FlagSide,
    /// How alike they are, in `[0, 1]`.
    pub score: f32,
}

impl FlagEvent {
    /// A flag on `left` and `right`. The two are put in order, so a flag reads
    /// the same however the comparison ran.
    #[must_use]
    pub fn new(left: FlagSide, right: FlagSide, score: f32) -> Self {
        let (left, right) = if left <= right {
            (left, right)
        } else {
            (right, left)
        };
        let id = event_key(&[
            &left.change,
            &left.path,
            &left.definition,
            &right.change,
            &right.path,
            &right.definition,
        ]);
        Self {
            id,
            left,
            right,
            score,
        }
    }
}

/// A short digest of `parts` that keeps their boundaries apart.
///
/// It is 16 hex digits and not a whole object id on purpose: `omo gc` keeps
/// every object whose full id is written in a control file.
#[must_use]
pub fn event_key(parts: &[&str]) -> String {
    let mut bytes = Vec::new();
    for part in parts {
        bytes.extend_from_slice(&(part.len() as u64).to_le_bytes());
        bytes.extend_from_slice(part.as_bytes());
    }
    let mut hex = Object::Blob(Blob::new(bytes)).id().hex();
    hex.truncate(16);
    hex
}

/// `text` with every full object id cut to 12 digits, so that a journal line
/// about a damaged object does not make that object a root for `omo gc`.
fn shorten_ids(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.len() == 64 {
            run.truncate(12);
        }
        out.push_str(run);
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() || ('a'..='f').contains(&c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The journal of `repo`.
#[must_use]
pub fn stats_path(repo: &Repository) -> PathBuf {
    repo.control_dir().join(STATS_FILE)
}

/// Append `events`, all at time `at`, to the journal at `path`.
///
/// They go out in one write to a file opened for appending, so concurrent `omo`
/// processes do not interleave. No lock is taken: some callers already hold the
/// repository's, which is not re-entrant.
///
/// # Errors
/// [`WorkError::Io`] if the journal cannot be written, [`WorkError::Decode`] if
/// an event cannot be encoded.
pub fn append(path: &Path, at: u64, events: &[Event]) -> Result<(), WorkError> {
    if events.is_empty() {
        return Ok(());
    }
    let io = |source| WorkError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(io)?;
    let mut out = String::new();
    // A write cut short by a crash must not swallow the next record too.
    if file.metadata().map_err(io)?.len() > 0 {
        let mut last = [0u8];
        file.seek(SeekFrom::End(-1)).map_err(io)?;
        file.read_exact(&mut last).map_err(io)?;
        if last != *b"\n" {
            out.push('\n');
        }
    }
    for event in events {
        let record = Record {
            at,
            event: event.clone(),
        };
        let line = serde_json::to_string(&record).map_err(|e| WorkError::Decode(e.to_string()))?;
        out.push_str(&shorten_ids(&line));
        out.push('\n');
    }
    file.write_all(out.as_bytes()).map_err(io)
}

/// The records of one or more journals, oldest first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Journal {
    /// The records.
    pub records: Vec<Record>,
    /// Lines that could not be read: torn by a crash, or written by a newer omo.
    pub unreadable: usize,
}

impl Journal {
    /// Read the journal at `path`. One that does not exist is empty.
    ///
    /// # Errors
    /// [`WorkError::Io`] if it exists and cannot be read.
    pub fn load(path: &Path) -> Result<Self, WorkError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(WorkError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let mut journal = Self::default();
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            match serde_json::from_slice(line) {
                Ok(record) => journal.records.push(record),
                Err(_) => journal.unreadable += 1,
            }
        }
        // Clocks step back; order in the file breaks ties.
        journal.records.sort_by_key(|r| r.at);
        Ok(journal)
    }

    /// Add the records of `other`, from another clone of the repository or an
    /// older copy of this journal.
    ///
    /// A record both have is taken once. Replayed after a dismissal of the same
    /// second, a copied incident would otherwise look like one that came back.
    pub fn join(&mut self, other: Self) {
        let line = |r: &Record| serde_json::to_string(r).unwrap_or_default();
        let mut held: BTreeMap<String, usize> = BTreeMap::new();
        for record in &self.records {
            *held.entry(line(record)).or_default() += 1;
        }
        self.records
            .extend(
                other
                    .records
                    .into_iter()
                    .filter(|record| match held.get_mut(&line(record)) {
                        Some(left) if *left > 0 => {
                            *left -= 1;
                            false
                        }
                        _ => true,
                    }),
            );
        self.records.sort_by_key(|r| r.at);
        self.unreadable += other.unreadable;
    }
}

/// How one target of the trial stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Good enough to go on to the review layer.
    Continue,
    /// Neither: fix the weak spot and run the trial again.
    Between,
    /// Stop, and extract the merge kernel.
    Stop,
    /// Nothing to judge yet.
    NoData,
}

/// The bounds of a share, in percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// At or above this, continue.
    pub go: u64,
    /// Below this, stop.
    pub stop: u64,
}

/// Conflicts resolved automatically (approved by Mark, 2026-12-24).
pub const MERGE_TARGET: Target = Target { go: 70, stop: 40 };
/// Duplicate flags that are correct (approved by Mark, 2026-12-24).
pub const FLAG_TARGET: Target = Target { go: 80, stop: 50 };
/// How long the trial runs.
pub const TRIAL_DAYS: u64 = 30;

impl Target {
    /// Where `good` out of `total` stands. Compared without rounding: 69.9%
    /// does not reach 70%.
    #[must_use]
    pub const fn judge(self, good: u64, total: u64) -> Verdict {
        if total == 0 {
            Verdict::NoData
        } else if good as u128 * 100 >= self.go as u128 * total as u128 {
            Verdict::Continue
        } else if (good as u128 * 100) < self.stop as u128 * total as u128 {
            Verdict::Stop
        } else {
            Verdict::Between
        }
    }
}

/// A flag and what was said about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Flag {
    /// The flag as first recorded.
    pub event: FlagEvent,
    /// When it was first raised.
    pub at: u64,
    /// The latest verdict, if anyone gave one.
    pub correct: Option<bool>,
}

/// An incident and whether it still counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incident {
    /// Its id.
    pub id: String,
    /// What was found.
    pub what: String,
    /// Whether content was lost or altered.
    pub corruption: bool,
    /// When it was last found.
    pub at: u64,
    /// Why it does not count, if it was dismissed after it was last found.
    pub dismissed: Option<String>,
}

/// The counts of the trial, from [`tally`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tally {
    /// Distinct files both sides changed.
    pub merges: Vec<MergeEvent>,
    /// Distinct flags, in the order of their ids. An id is a digest, so taking
    /// flags from the front to judge them is a fair sample.
    pub flags: Vec<Flag>,
    /// Checks that passed.
    pub checks: u64,
    /// Days, counted in UTC, on which a check passed.
    pub check_days: u64,
    /// When the last check passed.
    pub last_check: Option<u64>,
    /// Distinct incidents, oldest first.
    pub incidents: Vec<Incident>,
    /// The first record counted.
    pub first: Option<u64>,
}

/// Count `records`, which are in time order, from time `since` on.
///
/// A merge or flag belongs to the time it was first seen. Verdicts and
/// dismissals apply whenever they were given.
#[must_use]
pub fn tally(records: &[Record], since: u64) -> Tally {
    let mut merges: BTreeMap<&str, (u64, &MergeEvent)> = BTreeMap::new();
    let mut flags: BTreeMap<&str, Flag> = BTreeMap::new();
    let mut verdicts: BTreeMap<&str, bool> = BTreeMap::new();
    let mut incidents: BTreeMap<&str, Incident> = BTreeMap::new();
    let mut days = std::collections::BTreeSet::new();
    let mut out = Tally::default();
    for Record { at, event } in records {
        let counts = *at >= since;
        if counts && out.first.is_none() {
            out.first = Some(*at);
        }
        match event {
            Event::Merge(merge) => {
                merges.entry(&merge.key).or_insert((*at, merge));
            }
            Event::Flag(flag) => {
                flags.entry(&flag.id).or_insert_with(|| Flag {
                    event: flag.clone(),
                    at: *at,
                    correct: None,
                });
            }
            Event::Judged { flag, correct } => {
                verdicts.insert(flag, *correct);
            }
            Event::Check { .. } if counts => {
                out.checks += 1;
                out.last_check = Some(*at);
                days.insert(at / DAY);
            }
            Event::Incident {
                id,
                what,
                corruption,
            } if counts => {
                // Found again after it was dismissed, it counts again.
                incidents.insert(
                    id,
                    Incident {
                        id: id.clone(),
                        what: what.clone(),
                        corruption: *corruption,
                        at: *at,
                        dismissed: None,
                    },
                );
            }
            Event::Dismissed { incident, reason } => {
                if let Some(found) = incidents.get_mut(incident.as_str()) {
                    found.dismissed = Some(reason.clone());
                }
            }
            Event::Check { .. } | Event::Incident { .. } => {}
        }
    }
    out.merges = merges
        .into_values()
        .filter(|(at, _)| *at >= since)
        .map(|(_, merge)| merge.clone())
        .collect();
    out.flags = flags
        .into_iter()
        .filter(|(_, flag)| flag.at >= since)
        .map(|(id, flag)| Flag {
            correct: verdicts.get(id).copied(),
            ..flag
        })
        .collect();
    out.check_days = days.len() as u64;
    out.incidents = incidents.into_values().collect();
    out.incidents.sort_by_key(|i| i.at);
    out
}

impl Tally {
    /// How many files `tier` settled.
    #[must_use]
    pub fn in_tier(&self, tier: Tier) -> u64 {
        self.merges.iter().filter(|m| m.tier() == tier).count() as u64
    }

    /// Unresolved files that a plain line merge would have merged. Omo is worse
    /// than git on these.
    #[must_use]
    pub fn worse_than_lines(&self) -> u64 {
        self.merges
            .iter()
            .filter(|m| m.conflicts > 0 && m.line_conflicts == 0)
            .count() as u64
    }

    /// `(resolved, all)` over the files a plain line merge cannot settle, plus
    /// any that omo alone left in conflict. This is the figure the target is
    /// judged by: files git would merge anyway say nothing about omo.
    #[must_use]
    pub fn conflicts_resolved(&self) -> (u64, u64) {
        let resolved = self.in_tier(Tier::Structural);
        (resolved, resolved + self.in_tier(Tier::Conflict))
    }

    /// `(resolved, all)` over every file both sides changed.
    #[must_use]
    pub fn files_resolved(&self) -> (u64, u64) {
        let all = self.merges.len() as u64;
        (all - self.in_tier(Tier::Conflict), all)
    }

    /// `(correct, judged)` flags.
    #[must_use]
    pub fn flags_correct(&self) -> (u64, u64) {
        let judged = |want: bool| {
            self.flags
                .iter()
                .filter(|f| f.correct == Some(want))
                .count() as u64
        };
        let correct = judged(true);
        (correct, correct + judged(false))
    }

    /// Incidents that count, of corruption or of interop failure.
    pub fn open_incidents(&self, corruption: bool) -> impl Iterator<Item = &Incident> {
        self.incidents
            .iter()
            .filter(move |i| i.corruption == corruption && i.dismissed.is_none())
    }

    /// How the conflict target stands.
    #[must_use]
    pub fn merge_verdict(&self) -> Verdict {
        let (resolved, all) = self.conflicts_resolved();
        MERGE_TARGET.judge(resolved, all)
    }

    /// How the duplicate flag target stands.
    #[must_use]
    pub fn flag_verdict(&self) -> Verdict {
        let (correct, judged) = self.flags_correct();
        FLAG_TARGET.judge(correct, judged)
    }

    /// How the corruption target stands.
    #[must_use]
    pub fn corruption_verdict(&self) -> Verdict {
        if self.open_incidents(true).next().is_some() {
            Verdict::Stop
        } else if self.checks == 0 {
            Verdict::NoData
        } else {
            Verdict::Continue
        }
    }

    /// How the whole trial stands after `days` days. Corruption stops it at
    /// once. The shares are only final when the trial is over, so until then
    /// there is no verdict (`None`).
    #[must_use]
    pub fn verdict(&self, days: u64) -> Option<Verdict> {
        let all = [
            self.corruption_verdict(),
            self.merge_verdict(),
            self.flag_verdict(),
        ];
        if all[0] == Verdict::Stop {
            return Some(Verdict::Stop);
        }
        if days < TRIAL_DAYS {
            return None;
        }
        Some(
            [Verdict::Stop, Verdict::NoData, Verdict::Between]
                .into_iter()
                .find(|v| all.contains(v))
                .unwrap_or(Verdict::Continue),
        )
    }
}

/// The UTC calendar date of `at`, as `YYYY-MM-DD`.
#[must_use]
pub fn date_of(at: u64) -> String {
    // Civil-from-days, on years that start in March so leap days come last.
    let z = at / DAY + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The time at which the UTC calendar date `text` (`YYYY-MM-DD`) starts, or
/// `None` if it is not a date from 1970 to 9999.
#[must_use]
pub fn start_of_date(text: &str) -> Option<u64> {
    let mut parts = text.splitn(3, '-');
    let mut number = |digits: usize| -> Option<u64> {
        let part = parts.next()?;
        (part.len() == digits && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse().ok())?
    };
    let (year, month, day) = (number(4)?, number(2)?, number(2)?);
    if year < 1970 || !(1..=12).contains(&month) {
        return None;
    }
    let (y, mp) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let doy = (153 * mp + 2) / 5 + day.checked_sub(1)?;
    let days = y * 365 + y / 4 - y / 100 + y / 400 + doy;
    let at = days.checked_sub(719_468)? * DAY;
    // A day the month does not have comes back as another date.
    (date_of(at) == text).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn merge(key: &str, line_conflicts: u64, conflicts: u64) -> Event {
        Event::Merge(MergeEvent {
            key: key.to_owned(),
            path: "a.rs".to_owned(),
            line_conflicts,
            conflicts,
            driver: "rust-structural".to_owned(),
            reason: None,
        })
    }

    fn side(change: &str) -> FlagSide {
        FlagSide {
            change: change.to_owned(),
            path: "a.rs".to_owned(),
            definition: "f".to_owned(),
        }
    }

    fn flag(a: &str, b: &str) -> FlagEvent {
        FlagEvent::new(side(a), side(b), 0.9)
    }

    fn incident(id: &str, corruption: bool) -> Event {
        Event::Incident {
            id: id.to_owned(),
            what: "w".to_owned(),
            corruption,
        }
    }

    fn check() -> Event {
        Event::Check {
            what: "store".to_owned(),
            items: 1,
        }
    }

    fn count(events: &[Event]) -> Tally {
        let records: Vec<Record> = events
            .iter()
            .zip(0..)
            .map(|(event, at)| Record {
                at,
                event: event.clone(),
            })
            .collect();
        tally(&records, 0)
    }

    #[test]
    fn each_tier_is_told_apart_and_git_solvable_files_do_not_flatter() {
        let t = count(&[
            merge("a", 0, 0),
            merge("b", 2, 0),
            merge("c", 1, 1),
            merge("d", 0, 1),
        ]);
        assert_eq!(t.in_tier(Tier::Commutation), 1);
        assert_eq!(t.in_tier(Tier::Structural), 1);
        assert_eq!(t.in_tier(Tier::Conflict), 2);
        assert_eq!(t.worse_than_lines(), 1);
        assert_eq!(t.conflicts_resolved(), (1, 3));
        assert_eq!(t.files_resolved(), (2, 4));
        assert_eq!(t.merge_verdict(), Verdict::Stop);
    }

    #[test]
    fn targets_are_the_approved_ones_and_do_not_round() {
        let m = |good, total| MERGE_TARGET.judge(good, total);
        assert_eq!(m(70, 100), Verdict::Continue);
        assert_eq!(m(699, 1000), Verdict::Between);
        assert_eq!(m(40, 100), Verdict::Between);
        assert_eq!(m(399, 1000), Verdict::Stop);
        assert_eq!(m(0, 0), Verdict::NoData);
        let f = |good, total| FLAG_TARGET.judge(good, total);
        assert_eq!(f(4, 5), Verdict::Continue);
        assert_eq!(f(1, 2), Verdict::Between);
        assert_eq!(f(49, 100), Verdict::Stop);
    }

    #[test]
    fn a_flag_is_the_same_either_way_round_and_the_last_verdict_wins() {
        let f = flag("ws/a", "ws/b");
        assert_eq!(f, flag("ws/b", "ws/a"));
        assert_ne!(f.id, flag("ws/a", "ws/c").id);
        let judged = |correct| Event::Judged {
            flag: f.id.clone(),
            correct,
        };
        let t = count(&[
            Event::Flag(f.clone()),
            Event::Flag(flag("ws/a", "ws/c")),
            judged(false),
            Event::Flag(f.clone()),
            judged(true),
        ]);
        assert_eq!(t.flags.len(), 2);
        assert_eq!(t.flags_correct(), (1, 1), "unjudged flags do not count");
        assert_eq!(t.flag_verdict(), Verdict::Continue);
    }

    #[test]
    fn silence_is_not_a_clean_bill_of_health() {
        assert_eq!(count(&[]).corruption_verdict(), Verdict::NoData);
        assert_eq!(count(&[check()]).corruption_verdict(), Verdict::Continue);
        // An interop failure is reported, and is not corruption.
        let t = count(&[check(), incident("i", false)]);
        assert_eq!(t.corruption_verdict(), Verdict::Continue);
        assert_eq!(t.open_incidents(false).count(), 1);
    }

    #[test]
    fn a_dismissed_incident_counts_again_when_it_comes_back() {
        let dismiss = Event::Dismissed {
            incident: "i".to_owned(),
            reason: "the disk was full".to_owned(),
        };
        let mut events = vec![check(), incident("i", true), incident("i", true)];
        assert_eq!(count(&events).open_incidents(true).count(), 1);
        events.push(dismiss);
        let t = count(&events);
        assert_eq!(t.corruption_verdict(), Verdict::Continue);
        assert_eq!(t.incidents.len(), 1, "it stays on the record");
        events.push(incident("i", true));
        assert_eq!(count(&events).corruption_verdict(), Verdict::Stop);
    }

    #[test]
    fn only_corruption_ends_the_trial_early() {
        let good = [
            merge("a", 1, 0),
            Event::Flag(flag("a", "b")),
            Event::Judged {
                flag: flag("a", "b").id,
                correct: true,
            },
            check(),
        ];
        let t = count(&good);
        assert_eq!(t.verdict(29), None);
        assert_eq!(t.verdict(30), Some(Verdict::Continue));
        let mut bad = good.to_vec();
        bad.push(merge("b", 1, 1));
        assert_eq!(count(&bad).verdict(30), Some(Verdict::Between));
        bad.extend([merge("c", 1, 1), merge("d", 1, 1)]);
        assert_eq!(count(&bad).verdict(29), None);
        assert_eq!(count(&bad).verdict(30), Some(Verdict::Stop));
        let mut corrupt = good.to_vec();
        corrupt.push(incident("i", true));
        assert_eq!(count(&corrupt).verdict(1), Some(Verdict::Stop));
        assert_eq!(count(&[check()]).verdict(30), Some(Verdict::NoData));
    }

    #[test]
    fn since_goes_by_first_sight_but_takes_later_verdicts() {
        let old = flag("a", "b");
        let new = flag("a", "c");
        let at = |at, event| Record { at, event };
        let records = [
            at(1, Event::Flag(old.clone())),
            at(1, merge("a", 1, 1)),
            at(1, incident("i", true)),
            at(1, check()),
            at(5, Event::Flag(old)),
            at(5, merge("a", 1, 1)),
            at(6, Event::Flag(new.clone())),
            at(
                7,
                Event::Judged {
                    flag: new.id.clone(),
                    correct: false,
                },
            ),
        ];
        let t = tally(&records, 5);
        assert_eq!(t.merges, []);
        assert_eq!((t.flags.len(), t.flags_correct()), (1, (0, 1)));
        assert_eq!((t.checks, t.incidents.len(), t.first), (0, 0, Some(5)));
    }

    #[test]
    fn journal_round_trips_and_survives_a_torn_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATS_FILE);
        assert_eq!(Journal::load(&path).unwrap(), Journal::default());
        let events = [
            merge("a", 1, 0),
            Event::Flag(flag("a", "b")),
            check(),
            incident("i", true),
        ];
        append(&path, 7, &events).unwrap();
        let mut torn = std::fs::read(&path).unwrap();
        torn.extend_from_slice(b"{\"at\":8,\"ev");
        std::fs::write(&path, torn).unwrap();
        append(&path, 9, &[check()]).unwrap();
        let journal = Journal::load(&path).unwrap();
        assert_eq!(journal.unreadable, 1);
        let read: Vec<Event> = journal.records.iter().map(|r| r.event.clone()).collect();
        assert_eq!(read[..4], events);
        assert_eq!((journal.records[4].at, &read[4]), (9, &check()));
    }

    #[test]
    fn an_older_copy_does_not_bring_back_a_dismissed_incident() {
        let of = |events: &[Event]| Journal {
            records: events
                .iter()
                .map(|event| Record {
                    at: 5,
                    event: event.clone(),
                })
                .collect(),
            unreadable: 0,
        };
        let dismissed = Event::Dismissed {
            incident: "i".to_owned(),
            reason: "r".to_owned(),
        };
        let old = of(&[incident("i", true)]);
        let new = of(&[incident("i", true), dismissed.clone()]);
        let again = of(&[incident("i", true), dismissed, incident("i", true)]);
        for (a, b, open) in [(&old, &new, 0), (&new, &old, 0), (&again, &new, 1)] {
            let mut joined = a.clone();
            joined.join(b.clone());
            let t = tally(&joined.records, 0);
            assert_eq!(t.open_incidents(true).count(), open);
        }
    }

    #[test]
    fn a_record_about_a_damaged_object_does_not_pin_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATS_FILE);
        let id = Object::Blob(Blob::new(b"x".to_vec())).id();
        let event = Event::Incident {
            id: "i".to_owned(),
            what: format!("integrity check failed for object {id}"),
            corruption: true,
        };
        append(&path, 1, &[event]).unwrap();
        let mut found = std::collections::HashSet::new();
        crate::scan_ids(&std::fs::read(&path).unwrap(), &mut found);
        assert!(found.is_empty());
        let Event::Incident { what, .. } = &Journal::load(&path).unwrap().records[0].event else {
            panic!("an incident");
        };
        assert!(what.contains(&id.hex()[..12]), "{what}");
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(start_of_date("1970-01-01"), Some(0));
        assert_eq!(start_of_date("2026-12-24"), Some(1_798_070_400));
        assert_eq!(date_of(1_798_070_400 + DAY - 1), "2026-12-24");
        for bad in [
            "2026-02-29",
            "2026-13-01",
            "2026-00-10",
            "2026-1-1",
            "1969-12-31",
            "2026-04-31",
            "2026-04-00",
            "30d",
            "",
        ] {
            assert_eq!(start_of_date(bad), None, "{bad}");
        }
    }

    fn event() -> impl Strategy<Value = Event> {
        let name = prop::sample::select(vec!["a", "b", "c"]);
        prop_oneof![
            (name.clone(), 0..3u64, 0..3u64).prop_map(|(k, l, c)| merge(k, l, c)),
            (name.clone(), name.clone()).prop_map(|(a, b)| Event::Flag(flag(a, b))),
            (name.clone(), name.clone(), any::<bool>()).prop_map(|(a, b, correct)| {
                Event::Judged {
                    flag: flag(a, b).id,
                    correct,
                }
            }),
            Just(check()),
            (name.clone(), any::<bool>()).prop_map(|(i, c)| incident(i, c)),
            name.prop_map(|i| Event::Dismissed {
                incident: i.to_owned(),
                reason: "r".to_owned(),
            }),
        ]
    }

    proptest! {
        #[test]
        fn dates_round_trip_for_every_day(day in 0..2_900_000u64) {
            prop_assert_eq!(start_of_date(&date_of(day * DAY)), Some(day * DAY));
        }

        /// Z1, Z3, Z4.
        #[test]
        fn counts_add_up(events in prop::collection::vec(event(), 0..40)) {
            let t = count(&events);
            let tiers = [Tier::Commutation, Tier::Structural, Tier::Conflict];
            prop_assert_eq!(
                tiers.iter().map(|x| t.in_tier(*x)).sum::<u64>(),
                t.merges.len() as u64
            );
            let (correct, judged) = t.flags_correct();
            prop_assert!(correct <= judged && judged <= t.flags.len() as u64);
            let open = t.open_incidents(true).count();
            prop_assert_eq!(open > 0, t.corruption_verdict() == Verdict::Stop);
            for days in [0, 30] {
                if open > 0 {
                    prop_assert_eq!(t.verdict(days), Some(Verdict::Stop));
                }
            }
        }

        /// Z2.
        #[test]
        fn seeing_merges_and_flags_again_changes_nothing(
            events in prop::collection::vec(event(), 0..30),
        ) {
            let again: Vec<Event> = events
                .iter()
                .filter(|e| matches!(e, Event::Merge(_) | Event::Flag(_)))
                .cloned()
                .collect();
            let once = count(&events);
            let twice = count(&[events, again].concat());
            prop_assert_eq!(once.merges, twice.merges);
            prop_assert_eq!(once.flags, twice.flags);
        }

        /// Z5.
        #[test]
        fn a_better_share_never_gets_a_worse_verdict(total in 1..500u64, a in 0..500u64) {
            let rank = |good| match MERGE_TARGET.judge(good, total) {
                Verdict::Stop => 0,
                Verdict::Between => 1,
                Verdict::Continue => 2,
                Verdict::NoData => 9,
            };
            let a = a.min(total);
            prop_assert!(rank(a) <= rank((a + 1).min(total)));
        }
    }
}
