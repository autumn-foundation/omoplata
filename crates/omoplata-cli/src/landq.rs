//! `omo queue enqueue | dequeue | pending | run` — the persistent landing
//! queue and its single runner (ADR-0020, ADR-0008 Option C).
//!
//! Membership lives in [`LandingQueue`]; the runner lands each entry through
//! the same [`land_core`](crate::land_core) that `omo land` uses, so a queued
//! landing passes exactly the gates a direct one does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use omoplata_identity::{Submission, SubmissionId};
use omoplata_store::Repository;
use omoplata_work::{
    is_dirty, is_landed_at_tip, queued_tips, EntryOutcome, LandingQueue, OpLog, PendingEntry,
    ProcessedEntry, QueueRegistry, WorkspaceRegistry,
};

use crate::{exit, land_core, load_submission, oplog_path, report, resolve, resolve_remote, sync};

/// `omo queue enqueue <id...> [--queue Q]` — add submissions to the back of a
/// queue. The queue must exist and each submission must be recorded; the
/// queue's gates run when the runner reaches the entry, not here.
pub(crate) fn cmd_enqueue(
    repo: Option<PathBuf>,
    ids: &[String],
    queue: &str,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let registry = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
    let policy = registry.resolve(queue)?;
    for id in ids {
        load_submission(&repo, &SubmissionId::new(id))?;
    }
    let placed = LandingQueue::mutate_locked(&repo, |q| {
        let mut placed = Vec::with_capacity(ids.len());
        for id in ids {
            let seq = q.enqueue(SubmissionId::new(id), policy.name.clone())?;
            let position = q.pending_in(Some(&policy.name)).count();
            placed.push((id.clone(), seq, position));
        }
        Ok(placed)
    })?;
    for (id, seq, position) in placed {
        println!(
            "queued {id} in {} as {seq} (position {position})",
            policy.name
        );
    }
    Ok(())
}

/// `omo queue dequeue <id> [--queue Q] [--remote R]` — withdraw a waiting
/// submission, here or (ADR-0026) from a remote's queue.
pub(crate) fn cmd_dequeue(
    repo: Option<PathBuf>,
    id: &str,
    queue: &str,
    remote: Option<&str>,
) -> anyhow::Result<()> {
    let payload = sync::DequeuePayload {
        submission: id.to_owned(),
        queue: queue.to_owned(),
    };
    let message = match remote {
        None => withdraw(&resolve(repo)?, &payload)?,
        Some(remote) => {
            let local = Repository::open(resolve(repo)?)?;
            let r = resolve_remote(&local, remote)?;
            match sync::remote_base(&r.target) {
                Some(base) => {
                    let result = sync::dequeue(&base, &payload, r.token.as_deref())?;
                    if !result.ok {
                        anyhow::bail!("{}", result.message);
                    }
                    format!("{} on {}", result.message, r.name)
                }
                None => format!(
                    "{} on {}",
                    withdraw(Path::new(&r.target), &payload)?,
                    r.name
                ),
            }
        }
    };
    println!("{message}");
    Ok(())
}

/// Withdraw `payload.submission` from `payload.queue` in the repository at
/// `repo_path`; the shared body of `omo queue dequeue` and `POST /dequeue`.
pub(crate) fn withdraw(repo_path: &Path, payload: &sync::DequeuePayload) -> anyhow::Result<String> {
    let repo = Repository::open(repo_path)?;
    let entry = LandingQueue::mutate_locked(&repo, |q| {
        q.dequeue(&SubmissionId::new(&payload.submission), &payload.queue)
    })?;
    Ok(format!(
        "withdrew {} ({}) from {}",
        payload.submission, entry.seq, payload.queue
    ))
}

/// `omo queue pending [--queue Q] [--history] [--json] [--remote R]` — what is
/// waiting (and, with `--history`, what the runner recently did), here or
/// (ADR-0026) on a remote.
pub(crate) fn cmd_pending(
    repo: Option<PathBuf>,
    queue: Option<&str>,
    history: bool,
    json: bool,
    remote: Option<&str>,
) -> anyhow::Result<()> {
    let lq = match remote {
        None => {
            let repo = Repository::open(resolve(repo)?)?;
            LandingQueue::load(LandingQueue::path_in(&repo))?
        }
        Some(remote) => {
            let local = Repository::open(resolve(repo)?)?;
            let r = resolve_remote(&local, remote)?;
            match sync::remote_base(&r.target) {
                Some(base) => sync::fetch_queue(&base, r.token.as_deref())?,
                None => {
                    let there = Repository::open(&r.target).with_context(|| {
                        format!("cannot open remote {:?} at {}", r.name, r.target)
                    })?;
                    LandingQueue::load(LandingQueue::path_in(&there))?
                }
            }
        }
    };
    let pending: Vec<&PendingEntry> = lq.pending_in(queue).collect();
    let processed: Vec<&ProcessedEntry> = if history {
        lq.processed()
            .iter()
            .filter(|p| queue.is_none_or(|q| p.entry.queue == q))
            .collect()
    } else {
        Vec::new()
    };
    if json {
        return report::print_json(&serde_json::json!({
            "pending": pending,
            "processed": processed,
        }));
    }
    if pending.is_empty() {
        println!("no submissions queued");
    }
    for e in &pending {
        println!("{}  {}  {}", e.seq, e.queue, e.submission);
    }
    for p in &processed {
        println!("{}", describe(p));
    }
    Ok(())
}

/// One line for a processed entry.
fn describe(p: &ProcessedEntry) -> String {
    let e = &p.entry;
    match &p.outcome {
        EntryOutcome::Landed {
            message,
            carried,
            batch,
        } => {
            let how = if *batch > 1 {
                format!("landed in a batch of {batch}")
            } else {
                "landed".to_owned()
            };
            let tail = if *carried > 0 {
                format!(" (queue head carries {carried} conflict value(s))")
            } else {
                String::new()
            };
            format!(
                "{}  {}  {}  {how}: {message}{tail}",
                e.seq, e.queue, e.submission
            )
        }
        EntryOutcome::Refused { reason } => {
            format!(
                "{}  {}  {}  refused: {reason}",
                e.seq, e.queue, e.submission
            )
        }
    }
}

/// Options for `omo queue run`.
pub(crate) struct RunOptions {
    /// Drain only this queue (every queue when `None`).
    pub(crate) queue: Option<String>,
    /// Keep running and poll for new entries instead of exiting when idle.
    pub(crate) watch: bool,
    /// How long to sleep between polls in watch mode.
    pub(crate) interval: Duration,
    /// Print each outcome as one JSON line.
    pub(crate) json: bool,
    /// Land up to this many contiguous same-queue entries in one landing
    /// (ADR-0025). 1 lands one entry at a time.
    pub(crate) batch: usize,
}

/// `omo queue run` — become the repository's single landing runner and land
/// waiting entries in order. Each entry lands through [`land_core`] under the
/// queue's full policy; a refusal is recorded and the runner moves on.
///
/// Drain mode returns 0 when every entry landed clean, 3 when they landed but
/// a queue head carries conflict values, and 1 when any entry was refused.
/// Watch mode runs until interrupted.
pub(crate) fn cmd_run(repo: Option<PathBuf>, opts: &RunOptions) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let _runner = repo.try_lock_runner()?.ok_or_else(|| {
        anyhow::anyhow!(
            "another landing runner is already draining {}",
            repo.root().display()
        )
    })?;
    let filter = opts.queue.as_deref();
    if let Some(q) = filter {
        QueueRegistry::load(QueueRegistry::path_in(&repo))?.resolve(q)?;
    }
    if opts.watch {
        eprintln!(
            "landing runner: watching {} (every {} ms)",
            filter.unwrap_or("every queue"),
            opts.interval.as_millis()
        );
    }

    let mut refused = false;
    let mut carried = false;
    loop {
        let entries: Vec<PendingEntry> = LandingQueue::load(LandingQueue::path_in(&repo))?
            .batch(filter, opts.batch)
            .into_iter()
            .cloned()
            .collect();
        if entries.is_empty() {
            if opts.watch {
                std::thread::sleep(opts.interval);
                continue;
            }
            break;
        }
        let done = run_batch(&repo, &entries)?;
        for p in &done {
            match &p.outcome {
                EntryOutcome::Refused { .. } => refused = true,
                EntryOutcome::Landed { carried: n, .. } => carried |= *n > 0,
            }
        }
        let recorded = LandingQueue::mutate_locked(&repo, |q| {
            Ok(done
                .iter()
                .map(|p| q.complete(p.entry.seq, p.outcome.clone()))
                .collect::<Vec<bool>>())
        })?;
        for (p, recorded) in done.iter().zip(recorded) {
            if !recorded {
                eprintln!(
                    "landing runner: {} was withdrawn while it was being landed; its outcome is not recorded",
                    p.entry.seq
                );
            }
            if opts.json {
                report::print_json(p)?;
            } else {
                println!("{}", describe(p));
            }
        }
    }
    if refused {
        Ok(1)
    } else if carried {
        Ok(exit::CARRIED)
    } else {
        Ok(exit::OK)
    }
}

/// Land a non-empty prefix of `entries` (a [`LandingQueue::batch`]) and
/// return its outcomes in order (ADR-0025).
///
/// The batch is first trimmed to the entries that can share one landing:
/// it stops before an entry whose submission does not load, that is already
/// landed at its tip (crash recovery handles that one on its own turn), or
/// that shares a change with an earlier entry. Two or more entries go to
/// [`land_core`] together, the same call `omo land a b c` makes, so the batch
/// passes every gate a direct batch landing does. If the queue refuses the
/// batch, the runner retries its first half, and so on down to the head
/// alone (D6): an entry is only ever refused by an attempt that held it
/// alone, and what a refused batch leaves pending is batched again next.
fn run_batch(repo: &Repository, entries: &[PendingEntry]) -> anyhow::Result<Vec<ProcessedEntry>> {
    let mut n = batchable_prefix(repo, entries)?;
    while n > 1 {
        let ids: Vec<String> = entries[..n]
            .iter()
            .map(|e| e.submission.to_string())
            .collect();
        match land_core(repo, &ids, &entries[0].queue) {
            Ok(report) => {
                let landed = entries[..n]
                    .iter()
                    .enumerate()
                    .map(|(i, entry)| ProcessedEntry {
                        entry: entry.clone(),
                        outcome: EntryOutcome::Landed {
                            message: report
                                .landed
                                .get(i)
                                .map(|(_, m)| m.clone())
                                .unwrap_or_default(),
                            carried: report.rec.carried,
                            batch: n,
                        },
                    })
                    .collect();
                return Ok(landed);
            }
            Err(e) => {
                let half = n / 2;
                eprintln!(
                    "landing runner: {} refused a batch of {n} ({e:#}); retrying the first {half}",
                    entries[0].queue
                );
                n = half;
            }
        }
    }
    let head = &entries[0];
    Ok(vec![ProcessedEntry {
        entry: head.clone(),
        outcome: run_entry(repo, head)?,
    }])
}

/// How many leading entries of `entries` may land in one `land_core` call:
/// stop before one whose submission does not load, that is already landed at
/// its tip, or that shares a change with an earlier entry. Each of those
/// takes the one-entry path on its own turn.
fn batchable_prefix(repo: &Repository, entries: &[PendingEntry]) -> anyhow::Result<usize> {
    if entries.len() < 2 {
        return Ok(entries.len());
    }
    let refs = OpLog::load(oplog_path(repo))?.refs_now();
    let queues = QueueRegistry::load(QueueRegistry::path_in(repo))?;
    let mut seen = std::collections::BTreeSet::new();
    for (i, entry) in entries.iter().enumerate() {
        let Ok(sub) = load_submission(repo, &entry.submission) else {
            return Ok(i);
        };
        if is_landed_at_tip(&refs, &sub, &entry.queue, |q| queues.get(q).is_some())
            || sub.changes.iter().any(|c| seen.contains(c))
        {
            return Ok(i);
        }
        seen.extend(sub.changes.iter().cloned());
    }
    Ok(entries.len())
}

/// Land one entry, turning a refusal into an outcome. Only failures of the
/// runner's own bookkeeping (the op log cannot be read) are errors.
fn run_entry(repo: &Repository, entry: &PendingEntry) -> anyhow::Result<EntryOutcome> {
    let sub = match load_submission(repo, &entry.submission) {
        Ok(sub) => sub,
        Err(e) => {
            return Ok(EntryOutcome::Refused {
                reason: format!("{e:#}"),
            })
        }
    };
    // Crash recovery: a runner that died after landing but before recording
    // the outcome leaves the entry pending. Its refs already point at the
    // tips, so record it instead of landing it twice. A workspace with edits
    // not yet snapshotted has new work, so it goes through `land_core`,
    // which snapshots it, exactly as `omo land` would.
    let refs = OpLog::load(oplog_path(repo))?.refs_now();
    let queues = QueueRegistry::load(QueueRegistry::path_in(repo))?;
    if is_landed_at_tip(&refs, &sub, &entry.queue, |q| queues.get(q).is_some())
        && !has_unsnapshotted_work(repo, &sub, &refs)
    {
        return Ok(EntryOutcome::Landed {
            message: format!(
                "Submission {} was already landed in queue {} at its current tip",
                sub.id, entry.queue
            ),
            carried: crate::resolve::carried_in_queue(repo, &entry.queue)?,
            batch: 1,
        });
    }
    Ok(
        match land_core(repo, &[entry.submission.to_string()], &entry.queue) {
            Ok(report) => EntryOutcome::Landed {
                message: report
                    .landed
                    .first()
                    .map(|(_, m)| m.clone())
                    .unwrap_or_default(),
                carried: report.rec.carried,
                batch: 1,
            },
            Err(e) => EntryOutcome::Refused {
                reason: format!("{e:#}"),
            },
        },
    )
}

/// Whether any registered workspace of `sub`'s changes has edits that are not
/// yet snapshotted into the change's tip (the same workspaces `land_core`
/// auto-snapshots).
fn has_unsnapshotted_work(
    repo: &Repository,
    sub: &Submission,
    refs: &BTreeMap<String, omoplata_identity::CommitId>,
) -> bool {
    let Ok(reg) = WorkspaceRegistry::load(WorkspaceRegistry::path_in(repo)) else {
        return false;
    };
    for change in &sub.changes {
        for ws in reg.workspaces() {
            if &ws.change == change || ws.name == change.as_str() {
                // A workspace that can't be read (deleted, unreadable) has no
                // edits to snapshot; `land_core`'s auto-snapshot skips it the
                // same way. It must not stop the runner and block the queue.
                match is_dirty(repo, &ws.working_dir, refs.get(change.as_str())) {
                    Ok((true, _)) => return true,
                    Ok((false, _)) => {}
                    Err(e) => eprintln!(
                        "landing runner: skipping workspace {} ({}): {e}",
                        ws.name,
                        ws.working_dir.display()
                    ),
                }
            }
        }
    }
    false
}

/// The `queued(<queue>)` sets for every queue with waiting entries, for the
/// revset context. Submissions that no longer load are skipped.
pub(crate) fn queued_sets(
    repo: &Repository,
    refs: &BTreeMap<String, omoplata_identity::CommitId>,
) -> anyhow::Result<
    Vec<(
        String,
        std::collections::BTreeSet<omoplata_identity::CommitId>,
    )>,
> {
    let lq =
        LandingQueue::load(LandingQueue::path_in(repo)).context("reading the landing queue")?;
    let mut subs: BTreeMap<SubmissionId, Submission> = BTreeMap::new();
    let mut names: Vec<String> = Vec::new();
    for e in lq.pending() {
        if !names.contains(&e.queue) {
            names.push(e.queue.clone());
        }
        if !subs.contains_key(&e.submission) {
            if let Ok(sub) = load_submission(repo, &e.submission) {
                subs.insert(e.submission.clone(), sub);
            }
        }
    }
    Ok(names
        .into_iter()
        .map(|name| {
            let tips = queued_tips(&lq, &name, refs, &subs);
            (name, tips)
        })
        .collect())
}
