//! Reading and undoing history (ADR-0035): `omo log`, `omo show` and
//! `omo op undo`.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Context;
use omoplata_identity::{ChangeId, CommitId, SubmissionId};
use omoplata_store::Repository;
use omoplata_work::{
    diff_trees, ChangeNode, OpKind, OpLog, Operation, QueueRegistry, Revision, StackEntry,
    WorkError, Workspace, WorkspaceRegistry,
};

use crate::changes::{parse_id, to_stdout, write_change_line, write_file_diff, Bases};
use crate::git_bridge::submission_of_note;
use crate::stack::{conflicts_in, shared_stacks, state_of, transact, Tx};
use crate::{
    implied_workspace, load_submission, oplog_path, resolve, resolve_workspace, tree_merge,
};

/// The saved state the history commands read.
struct History {
    repo: Repository,
    log: OpLog,
    queues: QueueRegistry,
    reg: WorkspaceRegistry,
}

impl History {
    fn load(repo: Option<PathBuf>) -> anyhow::Result<Self> {
        let repo = Repository::open(resolve(repo)?)?;
        Ok(Self {
            log: OpLog::load(oplog_path(&repo))?,
            queues: QueueRegistry::load(QueueRegistry::path_in(&repo))?,
            reg: WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?,
            repo,
        })
    }

    /// The change `name` means: its id, `ws/<name>` without the prefix, or what
    /// the workspace `name` is editing.
    fn change(&self, name: &str) -> anyhow::Result<ChangeId> {
        let graph = self.log.graph();
        let id = ChangeId::new(name);
        if graph.get(&id).is_some() {
            return Ok(id);
        }
        if let Some(ws) = self.reg.get(name) {
            return Ok(ws.change.clone());
        }
        let id = ChangeId::new(format!("ws/{name}"));
        if graph.get(&id).is_some() {
            return Ok(id);
        }
        anyhow::bail!("no change or workspace named {name:?} (see `omo log`)")
    }

    /// The landings on `queue` still in effect, newest first.
    fn landings(&self, queue: &str) -> Vec<Landing<'_>> {
        let active = self.log.active(u64::MAX);
        let mut out: Vec<Landing<'_>> = Vec::new();
        for (op, _) in self.log.operations().iter().zip(active).filter(|(_, a)| *a) {
            let OpKind::SetRef {
                name, new: Some(_), ..
            } = &op.kind
            else {
                continue;
            };
            let registered = |q: &str| self.queues.get(q).is_some();
            let landed = omoplata_work::parse_landed_ref(name, registered);
            let Some(landed) = landed.filter(|l| l.queue == queue) else {
                continue;
            };
            let submission = op.note.as_deref().and_then(submission_of_note);
            let step = op.step.unwrap_or(op.seq);
            match out.last_mut() {
                Some(last) if last.step == step && last.submission == submission => {
                    last.changes.push(landed.change);
                }
                _ => out.push(Landing {
                    seq: op.seq,
                    step,
                    submission,
                    changes: vec![landed.change],
                }),
            }
        }
        out.reverse();
        out
    }

    fn write_landing(&self, out: &mut dyn Write, landing: &Landing<'_>) -> anyhow::Result<()> {
        write!(out, "  #{}", landing.seq)?;
        if let Some(id) = &landing.submission {
            write!(out, "  {id}")?;
            if let Ok(sub) = load_submission(&self.repo, &SubmissionId::new(id)) {
                write!(out, " {:?}", sub.title)?;
            }
        }
        writeln!(out, "  [{}]", landing.changes.join(", "))?;
        Ok(())
    }

    /// Say that older history is gone, if it is.
    fn write_horizon(&self, out: &mut dyn Write) -> anyhow::Result<()> {
        if let Some(checkpoint) = self.log.checkpoint() {
            writeln!(out, "history before #{} has expired", checkpoint.next)?;
        }
        Ok(())
    }
}

/// One submission's landing.
struct Landing<'a> {
    seq: u64,
    step: u64,
    submission: Option<String>,
    changes: Vec<&'a str>,
}

/// `omo log [change] [--workspace W] [--queue Q] [-n N]`.
pub(crate) fn cmd_log(
    repo: Option<PathBuf>,
    change: Option<&str>,
    workspace: Option<&str>,
    queue: &str,
    limit: usize,
) -> anyhow::Result<()> {
    let history = History::load(repo)?;
    history.queues.resolve(queue)?;
    if let Some(name) = change {
        let id = history.change(name)?;
        return to_stdout(|out| write_change_log(out, &history, &id, limit));
    }
    let ws = match workspace {
        Some(name) => Some(resolve_workspace(&history.reg, Some(name))?),
        None => implied_workspace(&history.reg)?,
    };
    to_stdout(|out| {
        // With no workspace picked, every one's stack is shown.
        let shown: Vec<&Workspace> = match ws {
            Some(ws) => vec![ws],
            None => history.reg.workspaces().iter().collect(),
        };
        for ws in shown {
            write_stack_log(out, &history, ws)?;
        }
        let landings = history.landings(queue);
        writeln!(out, "landed on {queue}:")?;
        for landing in landings.iter().take(limit) {
            history.write_landing(out, landing)?;
        }
        match landings.len().saturating_sub(limit) {
            0 if landings.is_empty() => writeln!(out, "  (nothing)")?,
            0 => {}
            more => writeln!(out, "  ({more} more; pass -n to see them)")?,
        }
        history.write_horizon(out)
    })
}

/// A workspace's stack, top first.
fn write_stack_log(out: &mut dyn Write, history: &History, ws: &Workspace) -> anyhow::Result<()> {
    writeln!(out, "workspace {}:", ws.name)?;
    let graph = history.log.graph();
    let entries = graph.stack_of(&ws.change);
    if entries.is_empty() {
        writeln!(out, "@ {}  no snapshot yet", ws.change)?;
    }
    for entry in entries.iter().rev() {
        let mark = if entry.change == ws.change { '@' } else { ' ' };
        let node = graph.get(&entry.change);
        let state = state_of(&history.repo, &history.queues, node, entry)?;
        write!(out, "{mark} {}  {state}", entry.change)?;
        if let Some(last) = node.and_then(ChangeNode::current) {
            write!(out, "  (last: #{} {})", last.seq, last.kind.as_str())?;
        }
        writeln!(out)?;
    }
    Ok(())
}

/// One change's revisions, newest first.
fn write_change_log(
    out: &mut dyn Write,
    history: &History,
    id: &ChangeId,
    limit: usize,
) -> anyhow::Result<()> {
    let graph = history.log.graph();
    let Some(node) = graph.get(id) else {
        writeln!(out, "change {id}")?;
        writeln!(out, "no snapshot yet")?;
        return Ok(());
    };
    writeln!(out, "change {id}")?;
    if let Some(below) = &node.parent {
        writeln!(out, "on top of: {below}")?;
    }
    if let Some(above) = graph.child(id) {
        writeln!(out, "below: {above}")?;
    }
    if let Some(folded) = &node.folded_into {
        writeln!(out, "folded into: {} (#{})", folded.change, folded.seq)?;
    }
    let registered = |q: &str| history.queues.get(q).is_some();
    for (queue, landed) in node.landings(id, registered) {
        writeln!(out, "landed on: {queue} at {}", landed.tip)?;
    }
    writeln!(out, "revisions:")?;
    for revision in node.revisions.iter().rev().take(limit) {
        write!(out, "  #{} {}", revision.seq, revision.kind.as_str())?;
        let op = history.log.get(revision.seq);
        if let Some(time) = op.and_then(|op| op.time.as_ref()) {
            write!(out, "  {time}")?;
        }
        writeln!(out, "  {}", revision.tree)?;
    }
    if node.revisions.len() > limit {
        let more = node.revisions.len() - limit;
        writeln!(out, "  ({more} more; pass -n to see them)")?;
    }
    history.write_horizon(out)
}

/// `omo show [change[@seq]]` — a change's edits.
pub(crate) fn cmd_show(
    repo: Option<PathBuf>,
    change: Option<&str>,
    workspace: Option<&str>,
    queue: &str,
) -> anyhow::Result<()> {
    let history = History::load(repo)?;
    let (id, seq) = match change {
        None => (
            resolve_workspace(&history.reg, workspace)?.change.clone(),
            None,
        ),
        Some(name) => match name.rsplit_once('@') {
            Some((name, seq)) => {
                let digits = seq.strip_prefix('#').unwrap_or(seq);
                let seq = digits
                    .parse::<u64>()
                    .with_context(|| format!("{seq:?} is not an operation number"))?;
                (history.change(name)?, Some(seq))
            }
            None => (history.change(name)?, None),
        },
    };
    let graph = history.log.graph();
    let node = graph.get(&id);
    let node = node.with_context(|| format!("change {id} has no snapshot yet"))?;
    let revision = match seq {
        None => node.current(),
        Some(seq) => node.revisions.iter().find(|r| r.seq == seq),
    };
    let revision = revision
        .with_context(|| format!("change {id} has no such revision (see `omo log {id}`)"))?;

    // Not what landing compares with: for a change that has landed, that is its
    // own landing, and the diff would be empty.
    let bases = Bases::load(&history.repo, queue)?;
    let (tree, held, label) = match &revision.base {
        Some(base) => {
            let tree = parse_id(base.as_str())?;
            let below = node.parent.as_ref();
            let label = below
                .filter(|_| node.current() == Some(revision))
                .map_or_else(
                    || "the tree it was last moved onto".to_owned(),
                    |below| format!("change {below}"),
                );
            (Some(tree.clone()), Some(tree), label)
        }
        None => {
            let base = bases.authored(&id)?;
            (base.tree, base.held, base.label)
        }
    };
    let tip = parse_id(revision.tree.as_str())?;
    let mut changes = diff_trees(&history.repo, tree.as_ref(), Some(&tip))?;
    // A base file the workspace never had is not one the change deleted.
    let held: BTreeSet<String> = omoplata_work::tree_paths(&history.repo, held.as_ref())?;
    changes.retain(|c| c.new.is_some() || held.contains(&c.path));

    let entry = StackEntry {
        change: id.clone(),
        base: revision.base.clone(),
        tip: revision.tree.clone(),
        source: None,
    };
    to_stdout(|out| {
        writeln!(out, "change {id}")?;
        writeln!(
            out,
            "revision: #{} {}",
            revision.seq,
            revision.kind.as_str()
        )?;
        writeln!(out, "tree: {}", revision.tree)?;
        writeln!(out, "base: {label}")?;
        write_state(out, &history, node, revision, &entry)?;
        for change in &changes {
            write_change_line(out, change)?;
        }
        if changes.is_empty() {
            writeln!(out, "no changes")?;
        }
        for change in &changes {
            writeln!(out)?;
            write_file_diff(out, &history.repo, change)?;
        }
        Ok(())
    })
}

fn write_state(
    out: &mut dyn Write,
    history: &History,
    node: &ChangeNode,
    revision: &Revision,
    entry: &StackEntry,
) -> anyhow::Result<()> {
    if node.current() != Some(revision) {
        writeln!(out, "state: replaced by a later revision")?;
    } else if let Some(folded) = &node.folded_into {
        writeln!(out, "state: folded into {}", folded.change)?;
    } else {
        let state = state_of(&history.repo, &history.queues, Some(node), entry)?;
        writeln!(out, "state: {state}")?;
    }
    Ok(())
}

/// `omo op undo [--to SEQ]` — undo the last step, or everything after `to`.
///
/// Takes the workspaces along: one whose change no longer exists goes back to
/// the change it was on, and files follow a change whose snapshot was undone.
/// Edits not in a snapshot are kept if they still apply; if they do not, the
/// undo is refused. So is one that would leave a stack with two editors.
pub(crate) fn cmd_op_undo(repo: Option<PathBuf>, to: Option<u64>) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let lines = transact(&repo, |tx| {
        let (refs, active) = (tx.log.refs_now(), tx.log.active(u64::MAX));
        let shared = shared_stacks(&tx.reg, &tx.log.graph());
        let first = tx.log.next_seq();
        let targets = match to {
            None => tx.log.undo_step()?,
            Some(seq) => tx.log.undo_to(seq)?,
        };
        let mut lines = Vec::new();
        for (i, target) in (first..).zip(&targets) {
            let summary = tx
                .log
                .get(*target)
                .map_or_else(|| format!("#{target}"), |op| op.kind.summary());
            lines.push(format!("#{i} undo of #{target}: {summary}"));
        }
        if targets.is_empty() {
            lines.push("nothing to undo".to_owned());
        }
        let after = tx.log.refs_now();
        for name in refs.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            match (refs.get(name), after.get(name)) {
                (Some(old), None) => lines.push(format!("  ref {name}: {old} -> (deleted)")),
                (Some(old), Some(new)) if old != new => {
                    lines.push(format!("  ref {name}: {old} -> {new}"));
                }
                (None, Some(new)) => lines.push(format!("  ref {name}: (created) -> {new}")),
                _ => {}
            }
        }

        // The operations whose effect came or went.
        let now = tx.log.active(u64::MAX);
        let toggled: Vec<(Operation, bool)> = tx
            .log
            .operations()
            .iter()
            .zip(active.iter().zip(&now))
            .filter(|(_, (was, is))| was != is)
            .map(|(op, (_, is))| (op.clone(), *is))
            .collect();
        for ws in tx.reg.workspaces().to_vec() {
            let tips = (refs.get(ws.change.as_str()), &after);
            follow(tx, &ws, &toggled, tips, &mut lines)?;
        }
        // Another workspace may have switched to a change that was on its own and
        // is in a stack again now (J9).
        let now_shared = shared_stacks(&tx.reg, &tx.log.graph());
        if let Some((a, b)) = now_shared.difference(&shared).next() {
            anyhow::bail!(
                "workspaces {a} and {b} would be editing the same stack, and a stack is edited in \
                 one workspace at a time. Switch one of them to another change or remove it, then \
                 undo again (nothing was undone)"
            );
        }
        Ok(lines)
    })?;
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

/// The change `ws` is on once the `toggled` operations came or went.
fn binding_after(
    ws: &Workspace,
    toggled: &[(Operation, bool)],
    refs: &std::collections::BTreeMap<String, CommitId>,
) -> ChangeId {
    let steps = |on: bool| {
        toggled.iter().filter_map(move |(op, is)| match &op.kind {
            OpKind::Restack {
                workspace,
                from,
                to,
                ..
            } if *workspace == ws.name && *is == on => Some((from, to)),
            _ => None,
        })
    };
    // A workspace that was switched since is only moved if it must be.
    let follows = |at: &ChangeId, step: &ChangeId| at == step || !refs.contains_key(at.as_str());
    let mut change = &ws.change;
    // What came back is older than what went, so it is taken from there.
    if let (Some((from, _)), Some((_, to))) = (steps(false).next(), steps(false).next_back()) {
        if follows(change, to) {
            change = from;
        }
    }
    if let (Some((from, _)), Some((_, to))) = (steps(true).next(), steps(true).next_back()) {
        if follows(change, from) {
            change = to;
        }
    }
    change.clone()
}

/// Take the workspace `ws` along with an undo. `old_tip` is what its change was
/// at, and `refs` are the refs now.
fn follow(
    tx: &mut Tx<'_>,
    ws: &Workspace,
    toggled: &[(Operation, bool)],
    (old_tip, refs): (
        Option<&CommitId>,
        &std::collections::BTreeMap<String, CommitId>,
    ),
    lines: &mut Vec<String>,
) -> anyhow::Result<()> {
    let change = binding_after(ws, toggled, refs);
    let moved = change != ws.change;
    if moved {
        tx.reg.set_change(&ws.name, change.clone())?;
        lines.push(format!(
            "  workspace {}: {} -> {change}",
            ws.name, ws.change
        ));
    }
    // A ref set from outside (a push, `omo ref set`) never moved any files, so
    // taking it back does not either.
    let outside = toggled.iter().any(|(op, _)| match &op.kind {
        OpKind::Commit { .. } | OpKind::Restack { .. } | OpKind::Undo { .. } => false,
        OpKind::SetRef { name, .. } => *name == ws.change.as_str(),
        OpKind::SetPhase { .. } => false,
        OpKind::Rebase { change, .. }
        | OpKind::Switch { change, .. }
        | OpKind::Resolve { change, .. } => *change == ws.change,
    });
    let (Some(old), Some(new)) = (old_tip, refs.get(change.as_str())) else {
        return Ok(());
    };
    if old == new || (outside && !moved) {
        return Ok(());
    }
    let on_disk = match omoplata_work::is_dirty(tx.repo, &ws.working_dir, Some(old)) {
        Ok((_, on_disk)) => on_disk,
        Err(e @ WorkError::HalfResolved { .. }) => {
            return Err(anyhow::Error::from(e).context(format!(
                "workspace {} holds a half-resolved conflict (nothing was undone)",
                ws.name
            )));
        }
        // Its directory is gone, say. There are no files to take along.
        Err(e) => {
            eprintln!(
                "warning: left the files of workspace {} alone: {e}",
                ws.name
            );
            return Ok(());
        }
    };
    let [old, new_id, disk] = [old, new, &on_disk].map(|id| parse_id(id.as_str()));
    let kept = tree_merge::rebase_tree(tx.repo, &old?, &new_id?, &disk?)?;
    let kept = match kept {
        Ok(tree) => {
            let tree = CommitId::new(tree.to_string());
            // Markers on disk that the change's snapshot does not know about
            // would be read back as plain text.
            if conflicts_in(tx.repo, &tree)? > conflicts_in(tx.repo, new)? {
                Err("they conflict with it".to_owned())
            } else {
                Ok(tree)
            }
        }
        Err(reason) => Err(reason),
    };
    let target = kept.map_err(|reason| {
        anyhow::anyhow!(
            "workspace {} has edits that are not in a snapshot and do not apply to what the undo \
             goes back to: {reason}. Record them with `omo stack`, then undo with `omo op undo \
             --to <N>` (nothing was undone)",
            ws.name
        )
    })?;
    tx.check_out(&ws.working_dir, &target, &on_disk);
    if target != on_disk {
        lines.push(format!("  workspace {}: files updated", ws.name));
    }
    Ok(())
}
