//! Working on a stack of changes (§5.9, ADR-0035): `omo stack`, `new`,
//! `update`, `reorder`, `split` and `fold`, and the snapshot that amends a change and
//! replays the ones above it. `omo absorb` is in [`crate::absorb`].
//!
//! The rules of each verb are in [`omoplata_work::stack`]. This module finds the
//! stack, supplies the merge, records one [`OpKind::Restack`] per step, and
//! brings the working copy along.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Context;
use omoplata_identity::{ChangeId, CommitId};
use omoplata_store::{ObjectId, Repository};
use omoplata_work::stack::{fold, in_step, insert, rebase_onto, reorder, split, sync};
use omoplata_work::{
    build_tree, flatten_values, AuthoredBase, Blocked, ChangeNode, OpKind, OpLog, QueueRegistry,
    SavedGraph, StackEntry, StackVerb, TreeFiles, Workspace, WorkspaceRegistry,
};

use crate::changes::{parse_id, Bases};
use crate::{carried_values_in, exit, oplog_path, resolve, resolve_workspace, tree_merge};

/// The repository's mutable state under its lock.
pub(crate) struct Tx<'a> {
    pub(crate) repo: &'a Repository,
    pub(crate) log: OpLog,
    pub(crate) reg: WorkspaceRegistry,
    /// The first operation of the current step.
    first: u64,
    checkouts: Vec<Checkout>,
}

/// A working copy to bring to `target` once the state is saved.
struct Checkout {
    dir: PathBuf,
    target: CommitId,
    /// What the directory holds now.
    holds: CommitId,
}

impl Tx<'_> {
    /// End the current undo step; what follows is another one.
    pub(crate) fn end_step(&mut self) {
        self.log.close_step(self.first);
        self.first = self.log.next_seq();
    }

    /// Check `target` out into `dir`, which holds `holds`, after the state is
    /// saved. The directory must have no edits that are not in `holds`.
    pub(crate) fn check_out(&mut self, dir: &Path, target: &CommitId, holds: &CommitId) {
        if target != holds {
            self.checkouts.push(Checkout {
                dir: dir.to_owned(),
                target: target.clone(),
                holds: holds.clone(),
            });
        }
    }
}

/// Run `f` on the op log and the workspace registry, then save both and update
/// the working copies, all under the repository lock: a snapshot taken by
/// another process never sees a change that moved and a directory that has not.
pub(crate) fn transact<T>(
    repo: &Repository,
    f: impl FnOnce(&mut Tx<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _lock = repo.lock()?;
    let log = OpLog::load(oplog_path(repo))?;
    let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(repo))?;
    let (first, old_reg) = (log.next_seq(), reg.clone());
    let mut tx = Tx {
        repo,
        log,
        reg,
        first,
        checkouts: Vec::new(),
    };
    let out = f(&mut tx)?;
    tx.end_step();
    if tx.log.next_seq() != first {
        tx.log.save(oplog_path(repo))?;
    }
    if tx.reg != old_reg {
        tx.reg.save(WorkspaceRegistry::path_in(repo))?;
    }
    for c in &tx.checkouts {
        omoplata_work::checkout(repo, &parse_id(c.target.as_str())?, &c.dir, Some(&c.holds))
            .with_context(|| format!("updating the files in {}", c.dir.display()))?;
    }
    Ok(out)
}

/// The merge a replay needs, over stored trees.
pub(crate) fn merge_in(
    repo: &Repository,
) -> impl FnMut(&CommitId, &CommitId, &CommitId) -> anyhow::Result<Result<CommitId, String>> + '_ {
    |base, onto, tip| {
        let rebased = tree_merge::rebase_tree(
            repo,
            &parse_id(base.as_str())?,
            &parse_id(onto.as_str())?,
            &parse_id(tip.as_str())?,
        )?;
        Ok(rebased.map(|tree| CommitId::new(tree.to_string())))
    }
}

/// How many conflict values the tree `tip` carries.
pub(crate) fn conflicts_in(repo: &Repository, tip: &CommitId) -> anyhow::Result<usize> {
    carried_values_in(repo, &flatten_values(repo, &parse_id(tip.as_str())?)?)
}

/// Another workspace that is editing a change of the stack `change` is in.
///
/// A step rewrites the whole stack and the working copy of the workspace that
/// takes it. A second working copy would be left behind, and its next snapshot
/// would take the step back, so a stack has one editor.
pub(crate) fn other_editor<'a>(
    reg: &'a WorkspaceRegistry,
    graph: &SavedGraph,
    change: &ChangeId,
    me: &str,
) -> Option<&'a Workspace> {
    let names = graph.stack_names(change);
    reg.workspaces()
        .iter()
        .find(|ws| ws.name != me && names.contains(&ws.change))
}

/// The pairs of workspaces that are editing the same stack, which should be none.
pub(crate) fn shared_stacks(
    reg: &WorkspaceRegistry,
    graph: &SavedGraph,
) -> BTreeSet<(String, String)> {
    let mut pairs = BTreeSet::new();
    for ws in reg.workspaces() {
        let names = graph.stack_names(&ws.change);
        if names.len() < 2 {
            continue;
        }
        for other in reg.workspaces() {
            if ws.name < other.name && names.contains(&other.change) {
                pairs.insert((ws.name.clone(), other.name.clone()));
            }
        }
    }
    pairs
}

/// Refuse to put the workspace `me` on `change` if that is part of a stack that
/// another workspace is editing.
pub(crate) fn require_free(
    reg: &WorkspaceRegistry,
    graph: &SavedGraph,
    change: &ChangeId,
    me: &str,
) -> anyhow::Result<()> {
    if graph.stack_names(change).len() < 2 {
        return Ok(());
    }
    if let Some(other) = other_editor(reg, graph, change, me) {
        anyhow::bail!(
            "change {change} is in the stack workspace {} is editing, and a stack is edited in one \
             workspace at a time. To build on it, start a workspace with `omo workspace add <name> \
             <path> --from {change}`",
            other.name
        );
    }
    Ok(())
}

/// The position of `change` in `entries`.
fn position(entries: &[StackEntry], change: &ChangeId) -> Option<usize> {
    entries.iter().position(|e| e.change == *change)
}

/// What [`record`] did.
pub(crate) struct Recorded {
    /// Whether the working copy had edits to record.
    pub(crate) dirty: bool,
    /// A change above that could not be replayed.
    pub(crate) blocked: Option<Blocked>,
}

/// Snapshot `ws` into its change if it has edits, and replay the changes above
/// it (amend anywhere, §5.9).
///
/// The snapshot always succeeds. A change that cannot be replayed, because a
/// path both sides changed cannot hold a conflict value, stays on the version it
/// was made on, and so do the ones above it. The next snapshot tries again.
pub(crate) fn record(tx: &mut Tx<'_>, ws: &Workspace) -> anyhow::Result<Recorded> {
    let before = tx.log.graph().stack_of(&ws.change);
    let at = position(&before, &ws.change);
    let Some(at) = at.filter(|_| before.len() > 1) else {
        let (_, dirty) = omoplata_work::auto_snapshot(tx.repo, &mut tx.log, ws)?;
        return Ok(Recorded {
            dirty,
            blocked: None,
        });
    };
    let tip = &before[at].tip;
    let (dirty, on_disk) = omoplata_work::is_dirty(tx.repo, &ws.working_dir, Some(tip))?;
    let mut after = before.clone();
    if dirty {
        after[at].tip.clone_from(&on_disk);
        after[at].source = None;
    }
    let blocked = sync(&mut after, merge_in(tx.repo))?;
    let others_moved = (0..after.len()).any(|i| i != at && after[i] != before[i]);
    if !others_moved && after[at].base == before[at].base {
        omoplata_work::auto_snapshot(tx.repo, &mut tx.log, ws)?;
        return Ok(Recorded { dirty, blocked });
    }

    let verb = StackVerb::Amend {
        change: ws.change.clone(),
    };
    report_replayed(tx.repo, &before, &after)?;
    tx.check_out(&ws.working_dir, &after[at].tip, &on_disk);
    push_step(tx, ws, verb, ws.change.clone(), before, after);
    Ok(Recorded { dirty, blocked })
}

/// Say on stderr which changes a step replayed and which of them conflict now.
fn report_replayed(
    repo: &Repository,
    before: &[StackEntry],
    after: &[StackEntry],
) -> anyhow::Result<()> {
    for entry in after {
        let old = before.iter().find(|e| e.change == entry.change);
        if entry.source.is_none() || old == Some(entry) {
            continue;
        }
        let had = old.map_or(Ok(0), |e| conflicts_in(repo, &e.tip))?;
        let has = conflicts_in(repo, &entry.tip)?;
        let note = if has > had {
            format!(", now carrying {has} conflict value(s)")
        } else {
            String::new()
        };
        eprintln!("rebased {}{note}", entry.change);
    }
    Ok(())
}

pub(crate) fn warn_blocked(blocked: Option<&Blocked>) {
    if let Some(Blocked { change, reason }) = blocked {
        eprintln!(
            "warning: {change} could not be rebased onto the change below it: {reason}. It and \
             the changes above it still build on the earlier version. Switch to {change} and make \
             those files match the change below it, or take the edit back with `omo op undo`"
        );
    }
}

fn push_step(
    tx: &mut Tx<'_>,
    ws: &Workspace,
    verb: StackVerb,
    to: ChangeId,
    before: Vec<StackEntry>,
    after: Vec<StackEntry>,
) {
    tx.log.append(
        OpKind::Restack {
            workspace: ws.name.clone(),
            verb,
            from: ws.change.clone(),
            to,
            before,
            after,
        },
        None,
    );
}

/// A workspace whose edits are recorded and whose stack is in step: what every
/// verb starts from.
pub(crate) struct Ready {
    pub(crate) ws: Workspace,
    /// The stack, bottom first. Never empty.
    pub(crate) entries: Vec<StackEntry>,
    /// The workspace's change in `entries`.
    pub(crate) at: usize,
    /// The change's tip before its edits were recorded just now, if there were
    /// any.
    pub(crate) recorded_over: Option<CommitId>,
}

/// Prepare the workspace `name` for a verb. Its snapshot is an undo step of its
/// own, so undoing the verb keeps the edits.
pub(crate) fn ready(tx: &mut Tx<'_>, name: Option<&str>) -> anyhow::Result<Ready> {
    let ws = resolve_workspace(&tx.reg, name)?.clone();
    let graph = tx.log.graph();
    if let Some(other) = other_editor(&tx.reg, &graph, &ws.change, &ws.name) {
        anyhow::bail!(
            "workspace {} is editing the same stack, and its files would be left behind; switch it \
             to another change first (nothing was changed)",
            other.name
        );
    }
    let old_tip = tx.log.refs_now().get(ws.change.as_str()).cloned();
    let Recorded { dirty, blocked } = record(tx, &ws)?;
    if old_tip.is_none() && !dirty {
        // An empty workspace has nothing to snapshot, but its change must have
        // a tree before another can build on it.
        let empty = CommitId::new(build_tree(tx.repo, &TreeFiles::new())?.to_string());
        tx.log.append(
            OpKind::Commit {
                workspace: ws.name.clone(),
                change: ws.change.clone(),
                tree: empty,
                parent: None,
                message: None,
            },
            None,
        );
    }
    if let Some(Blocked { change, reason }) = blocked {
        anyhow::bail!(
            "{change} is not rebased onto the change below it: {reason}. Switch to it and make \
             those files match the change below first (nothing was changed)"
        );
    }
    tx.end_step();
    let entries = tx.log.graph().stack_of(&ws.change);
    let at = position(&entries, &ws.change)
        .with_context(|| format!("change {} has no snapshot", ws.change))?;
    anyhow::ensure!(in_step(&entries), "the stack of {} is damaged", ws.change);
    Ok(Ready {
        ws,
        entries,
        at,
        recorded_over: dirty.then_some(old_tip).flatten(),
    })
}

/// Record the step `verb` that makes `ready`'s stack `after` and leaves the
/// workspace on `to`. Returns whether a change carries conflict values that it
/// did not before.
pub(crate) fn finish(
    tx: &mut Tx<'_>,
    ready: Ready,
    verb: StackVerb,
    to: ChangeId,
    after: Vec<StackEntry>,
) -> anyhow::Result<bool> {
    let Ready {
        ws, entries, at, ..
    } = ready;
    let target = position(&after, &to).map(|i| after[i].tip.clone());
    let target = target.with_context(|| format!("change {to} is not in the stack"))?;
    report_replayed(tx.repo, &entries, &after)?;
    let mut conflicts = false;
    for old in &entries {
        if let Some(new) = after.iter().find(|e| e.change == old.change) {
            conflicts |= new.tip != old.tip
                && conflicts_in(tx.repo, &new.tip)? > conflicts_in(tx.repo, &old.tip)?;
        }
    }
    tx.check_out(&ws.working_dir, &target, &entries[at].tip);
    push_step(tx, &ws, verb, to.clone(), entries, after);
    tx.reg.set_change(&ws.name, to)?;
    Ok(conflicts)
}

/// Exit code 3 if a verb left new conflict values in the stack (ADR-0011).
pub(crate) const fn exit_code(conflicts: bool) -> i32 {
    if conflicts {
        exit::CARRIED
    } else {
        exit::OK
    }
}

/// The tree the bottom change of a stack edits: the queue's state when the
/// stack was started, without the files the workspace never had. Those are not
/// in any of the stack's trees, and would look deleted next to them.
pub(crate) fn floor(tx: &Tx<'_>, queue: &str, bottom: &StackEntry) -> anyhow::Result<CommitId> {
    if let Some(base) = &bottom.base {
        return Ok(base.clone());
    }
    if matches!(
        tx.log.authored_refs(bottom.change.as_str()),
        AuthoredBase::Expired
    ) {
        anyhow::bail!(
            "what {} was started from has expired from the op log, so its edits cannot be told \
             from what was there before (nothing was changed)",
            bottom.change
        );
    }
    let base = Bases::load(tx.repo, queue)?
        .with_log(tx.log.clone())
        .authored(&bottom.change)?;
    let mut files = match &base.tree {
        Some(tree) => flatten_values(tx.repo, tree)?,
        None => TreeFiles::new(),
    };
    let has = flatten_values(tx.repo, &parse_id(bottom.tip.as_str())?)?;
    let held = omoplata_work::tree_paths(tx.repo, base.held.as_ref())?;
    files.retain(|path, _| has.contains_key(path) || held.contains(path));
    Ok(CommitId::new(build_tree(tx.repo, &files)?.to_string()))
}

/// Whether `change` has landed on any queue.
pub(crate) fn has_landed(graph: &SavedGraph, queues: &QueueRegistry, change: &ChangeId) -> bool {
    let registered = |q: &str| queues.get(q).is_some();
    let node = graph.get(change);
    node.is_some_and(|n| n.landings(change, registered).next().is_some())
}

/// Refuse to rewrite a change that landed: what it was is public now (P5).
fn require_draft(tx: &Tx<'_>, change: &ChangeId, verb: &str) -> anyhow::Result<()> {
    let queues = QueueRegistry::load(QueueRegistry::path_in(tx.repo))?;
    if has_landed(&tx.log.graph(), &queues, change) {
        anyhow::bail!(
            "cannot {verb} {change}: it has landed. Put further edits in it or in a new change \
             (`omo new`) instead (nothing was changed)"
        );
    }
    Ok(())
}

/// Find the change `name` means in a stack: its id, or for `ws/<name>` just the
/// workspace's name.
pub(crate) fn find(entries: &[StackEntry], name: &str) -> anyhow::Result<usize> {
    let ws = format!("ws/{name}");
    let is = |id: &str| entries.iter().position(|e| e.change.as_str() == id);
    is(name).or_else(|| is(&ws)).with_context(|| {
        let names: Vec<&str> = entries.iter().map(|e| e.change.as_str()).collect();
        format!(
            "no change {name:?} in this stack: [{}] (nothing was changed)",
            names.join(", ")
        )
    })
}

/// The id for a new change: `name` if it is usable, or the first free
/// `ws/<workspace>.<n>`.
fn new_change_id(tx: &Tx<'_>, ws: &Workspace, name: Option<String>) -> anyhow::Result<ChangeId> {
    let (graph, refs) = (tx.log.graph(), tx.log.refs_now());
    let taken = |id: &str| {
        graph.get(&ChangeId::new(id)).is_some()
            || refs.contains_key(id)
            || tx.reg.workspaces().iter().any(|w| {
                w.name == id || w.change.as_str() == id || id.strip_prefix("ws/") == Some(&w.name)
            })
    };
    let Some(name) = name else {
        let mut ids = (2..).map(|n| format!("ws/{}.{n}", ws.name));
        let free = ids.find(|id| !taken(id));
        return free.map(ChangeId::new).context("no free change name");
    };
    let word = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
    let segments_ok = name
        .split('/')
        .all(|s| !s.is_empty() && s.chars().all(word));
    let reserved = ["public", "reconciled", "remotes", "ws", "git"];
    let first = name.split('/').next().unwrap_or_default();
    anyhow::ensure!(
        segments_ok && !reserved.contains(&first),
        "{name:?} cannot name a change: use letters, digits, `_`, `-`, `.` and `/`, and do not \
         start with {} (nothing was changed)",
        reserved.map(|r| format!("`{r}/`")).join(", ")
    );
    anyhow::ensure!(
        !taken(&name),
        "the name {name:?} is already in use (nothing was changed)"
    );
    Ok(ChangeId::new(name))
}

/// `omo new [name]` — start a change on top of the workspace's current one.
pub(crate) fn cmd_new(
    repo: Option<PathBuf>,
    name: Option<String>,
    workspace: Option<&str>,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let (new, below, ws) = transact(&repo, |tx| {
        let ready = ready(tx, workspace)?;
        let new = new_change_id(tx, &ready.ws, name)?;
        let (below, ws) = (ready.ws.change.clone(), ready.ws.name.clone());
        let after = insert(&ready.entries, ready.at, new.clone());
        let verb = StackVerb::New {
            change: new.clone(),
        };
        finish(tx, ready, verb, new.clone(), after)?;
        Ok((new, below, ws))
    })?;
    println!("started change {new} on top of {below} in workspace {ws}");
    Ok(exit::OK)
}

/// `omo update` — replay the workspace's stack onto the queue as it is now
/// (ADR-0037).
pub(crate) fn cmd_update(
    repo: Option<PathBuf>,
    workspace: Option<&str>,
    queue: &str,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let updated = transact(&repo, |tx| {
        let ready = ready(tx, workspace)?;
        for entry in &ready.entries {
            require_draft(tx, &entry.change, "update")?;
        }
        let head = Bases::load(tx.repo, queue)?
            .with_log(tx.log.clone())
            .now()?;
        let head = head.with_context(|| format!("nothing has landed on {queue} yet"))?;
        let onto = CommitId::new(head.to_string());
        let floor = floor(tx, queue, &ready.entries[0])?;
        let mut after = ready.entries.clone();
        let blocked = rebase_onto(&mut after, &floor, &onto, merge_in(tx.repo))?;
        if let Some(Blocked { change, reason }) = blocked {
            anyhow::bail!(
                "{change} does not apply to {queue} as it is now: {reason}. Make those files \
                 match {queue} in the workspace first (nothing was changed)"
            );
        }
        if after[0].tip == ready.entries[0].tip && floor == onto {
            return Ok(None);
        }
        let (to, name) = (ready.ws.change.clone(), ready.ws.name.clone());
        let conflicts = finish(tx, ready, StackVerb::Update { onto }, to, after.clone())?;
        Ok(Some((after, name, conflicts)))
    })?;
    let Some((after, name, conflicts)) = updated else {
        println!("already on the latest {queue}");
        return Ok(exit::OK);
    };
    println!(
        "updated [{}] in workspace {name} to the latest {queue}",
        names(&after)
    );
    if conflicts {
        eprintln!(
            "resolve the conflicts in workspace {name}, or take the update back with `omo op undo`"
        );
    }
    Ok(exit_code(conflicts))
}

/// `omo reorder <index>` — swap the changes at `index` and `index + 1`.
pub(crate) fn cmd_reorder(
    repo: Option<PathBuf>,
    index: usize,
    workspace: Option<&str>,
    queue: &str,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let (after, conflicts) = transact(&repo, |tx| {
        let ready = ready(tx, workspace)?;
        let (Some(lower), Some(upper)) = (
            ready.entries.get(index),
            ready.entries.get(index.saturating_add(1)),
        ) else {
            anyhow::bail!(
                "no pair of changes at {index}: the stack has {} change(s), counted from 0 at the \
                 bottom (nothing was changed)",
                ready.entries.len()
            );
        };
        require_draft(tx, &lower.change, "reorder")?;
        require_draft(tx, &upper.change, "reorder")?;
        let verb = StackVerb::Reorder {
            down: upper.change.clone(),
            up: lower.change.clone(),
        };
        // Only the bottom pair reads the floor.
        let floor = match index {
            0 => floor(tx, queue, lower)?,
            _ => lower.tip.clone(),
        };
        let after = reorder(&ready.entries, index, &floor, merge_in(tx.repo))?;
        let after = after.map_err(|Blocked { change, reason }| {
            anyhow::anyhow!(
                "{change} depends on {}: {reason} (nothing was changed)",
                lower.change
            )
        })?;
        let to = ready.ws.change.clone();
        let conflicts = finish(tx, ready, verb, to, after.clone())?;
        Ok((after, conflicts))
    })?;
    println!("stack changes: [{}]", names(&after));
    Ok(exit_code(conflicts))
}

/// `omo fold [change]` — merge a change into the one below it.
pub(crate) fn cmd_fold(
    repo: Option<PathBuf>,
    change: Option<&str>,
    workspace: Option<&str>,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let (gone, into) = transact(&repo, |tx| {
        let ready = ready(tx, workspace)?;
        let at = change.map_or(Ok(ready.at), |c| find(&ready.entries, c))?;
        let gone = ready.entries[at].change.clone();
        let into = at
            .checked_sub(1)
            .map(|below| ready.entries[below].change.clone());
        let into = into.with_context(|| {
            format!("{gone} is at the bottom of its stack; there is no change below to fold it into (nothing was changed)")
        })?;
        require_draft(tx, &gone, "fold")?;
        require_draft(tx, &into, "fold into")?;
        let verb = StackVerb::Fold {
            change: gone.clone(),
            into: into.clone(),
        };
        let to = if ready.ws.change == gone {
            into.clone()
        } else {
            ready.ws.change.clone()
        };
        let after = fold(&ready.entries, at);
        finish(tx, ready, verb, to, after)?;
        Ok((gone, into))
    })?;
    println!("folded {gone} into {into}");
    Ok(exit::OK)
}

/// `omo split <path>... [--change C] [--name N]` — keep the edits to `paths` in
/// the change and move the rest into a new change on top of it.
pub(crate) fn cmd_split(
    repo: Option<PathBuf>,
    paths: &[String],
    change: Option<&str>,
    name: Option<String>,
    workspace: Option<&str>,
    queue: &str,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let (kept, rest) = transact(&repo, |tx| {
        let ready = ready(tx, workspace)?;
        let at = change.map_or(Ok(ready.at), |c| find(&ready.entries, c))?;
        let entry = &ready.entries[at];
        let kept = entry.change.clone();
        require_draft(tx, &kept, "split")?;
        let rest = new_change_id(tx, &ready.ws, name)?;
        let base = match &entry.base {
            Some(base) => base.clone(),
            None => floor(tx, queue, entry)?,
        };
        let part = keep_paths(tx.repo, &base, &entry.tip, paths)?;
        let after = split(&ready.entries, at, part, rest.clone());
        let verb = StackVerb::Split {
            change: kept.clone(),
            rest: rest.clone(),
        };
        // The files on disk are the whole edit, which the upper half ends at.
        let to = if ready.ws.change == kept {
            rest.clone()
        } else {
            ready.ws.change.clone()
        };
        finish(tx, ready, verb, to, after)?;
        Ok((kept, rest))
    })?;
    println!("split {kept}: the rest of its edits are in {rest}, on top of it");
    Ok(exit::OK)
}

/// The tree `base` with only the edits of `base -> tip` that are at or below one
/// of `paths`.
fn keep_paths(
    repo: &Repository,
    base: &CommitId,
    tip: &CommitId,
    paths: &[String],
) -> anyhow::Result<CommitId> {
    let mut files = flatten_values(repo, &parse_id(base.as_str())?)?;
    let all = flatten_values(repo, &parse_id(tip.as_str())?)?;
    let changed: Vec<String> = files
        .keys()
        .chain(all.keys())
        .filter(|p| files.get(*p) != all.get(*p))
        .cloned()
        .collect();
    let under = |path: &str, chosen: &str| {
        let chosen = chosen.trim_start_matches("./").trim_end_matches('/');
        path == chosen
            || path
                .strip_prefix(chosen)
                .is_some_and(|r| r.starts_with('/'))
    };
    for chosen in paths {
        anyhow::ensure!(
            changed.iter().any(|p| under(p, chosen)),
            "the change does not touch {chosen:?} (nothing was changed)"
        );
    }
    let (kept, moved): (Vec<&String>, Vec<&String>) = changed
        .iter()
        .partition(|p| paths.iter().any(|chosen| under(p, chosen)));
    anyhow::ensure!(
        !moved.is_empty(),
        "those are all the files the change touches, so there is nothing to split off (nothing \
         was changed)"
    );
    // Deletions first: a directory may have become a file.
    for path in &kept {
        files.remove(*path);
    }
    for path in kept {
        if let Some(file) = all.get(path) {
            files.insert(path.clone(), file.clone());
        }
    }
    let tree = build_tree(repo, &files).context(
        "those paths cannot be split from the rest: one part has a file where the other has a \
         directory (nothing was changed)",
    )?;
    Ok(CommitId::new(tree.to_string()))
}

fn names(entries: &[StackEntry]) -> String {
    let names: Vec<&str> = entries.iter().map(|e| e.change.as_str()).collect();
    names.join(", ")
}

/// `omo stack [--workspace <name>]` — snapshot a workspace, replay the changes
/// above the one it edits, and show its stack.
pub(crate) fn cmd_stack(repo: Option<PathBuf>, workspace: Option<&str>) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let (ws, recorded, log) = transact(&repo, |tx| {
        let ws = resolve_workspace(&tx.reg, workspace)?.clone();
        let recorded = record(tx, &ws)?;
        Ok((ws, recorded, tx.log.clone()))
    })?;
    warn_blocked(recorded.blocked.as_ref());

    let graph = log.graph();
    let entries = graph.stack_of(&ws.change);
    let tip = position(&entries, &ws.change).map_or("(empty)", |at| entries[at].tip.as_str());
    println!("workspace: {} (change: {})", ws.name, ws.change);
    println!("  tip commit: {tip}");
    let shown = if entries.is_empty() {
        ws.change.to_string()
    } else {
        names(&entries)
    };
    println!("  stack changes: [{shown}]");
    if entries.len() > 1 {
        let registry = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
        for (i, entry) in entries.iter().enumerate().rev() {
            let mark = if entry.change == ws.change { '@' } else { ' ' };
            let state = state_of(&repo, &registry, graph.get(&entry.change), entry)?;
            println!("  {mark} {i}  {}  {state}", entry.change);
        }
    }
    Ok(())
}

/// Whether a change is a draft or where it landed, and what it carries.
pub(crate) fn state_of(
    repo: &Repository,
    registry: &QueueRegistry,
    node: Option<&ChangeNode>,
    entry: &StackEntry,
) -> anyhow::Result<String> {
    let mut parts = Vec::new();
    let registered = |q: &str| registry.get(q).is_some();
    let landings = node.map(|n| n.landings(&entry.change, registered));
    for (queue, landed) in landings.into_iter().flatten() {
        let edited = landed.tip != entry.tip && landed.base == entry.base;
        let since = if edited { ", edited since" } else { "" };
        parts.push(format!("landed on {queue}{since}"));
    }
    if parts.is_empty() {
        parts.push("draft".to_owned());
    }
    match conflicts_in(repo, &entry.tip)? {
        0 => {}
        n => parts.push(format!("{n} conflict value(s)")),
    }
    Ok(parts.join(", "))
}

/// Order `changes` so that each comes after the ones it is stacked on. Changes
/// of different stacks keep their places.
pub(crate) fn order_by_stack(graph: &SavedGraph, changes: &mut [ChangeId]) {
    let stacks: Vec<Vec<ChangeId>> = changes.iter().map(|c| graph.stack_names(c)).collect();
    let mut placed = vec![false; changes.len()];
    for i in 0..changes.len() {
        if placed[i] {
            continue;
        }
        let slots: Vec<usize> = (i..changes.len())
            .filter(|j| stacks[*j] == stacks[i])
            .collect();
        let mut members: Vec<ChangeId> = slots.iter().map(|j| changes[*j].clone()).collect();
        members.sort_by_key(|c| stacks[i].iter().position(|s| s == c));
        for (slot, member) in slots.into_iter().zip(members) {
            changes[slot] = member;
            placed[slot] = true;
        }
    }
}

/// Refuse a change that was folded into another: its edits are there now.
pub(crate) fn require_not_folded<'a>(
    graph: &SavedGraph,
    changes: impl IntoIterator<Item = &'a ChangeId>,
) -> anyhow::Result<()> {
    for change in changes {
        if let Some(into) = graph.get(change).and_then(|n| n.folded_into.as_ref()) {
            anyhow::bail!(
                "change {change} was folded into {}; submit that one instead",
                into.change
            );
        }
    }
    Ok(())
}

/// The change right below `change` in its stack, unless `among` has it or it
/// landed on `queue`: landing `change` leaves that one behind.
pub(crate) fn left_behind(
    graph: &SavedGraph,
    queue: &str,
    change: &ChangeId,
    among: &[ChangeId],
) -> Option<ChangeId> {
    let below = graph.get(change)?.parent.clone()?;
    let landed = graph
        .get(&below)?
        .landed
        .contains_key(&omoplata_work::queue_ref(queue, &below));
    (!landed && !among.contains(&below)).then_some(below)
}

/// Whether a change above `change` in its stack is in `among` too. Its tree
/// includes what `change` did.
pub(crate) fn covered(graph: &SavedGraph, change: &ChangeId, among: &[ChangeId]) -> bool {
    let stack = graph.stack_names(change);
    let above = stack.iter().skip_while(|c| *c != change).skip(1);
    above.into_iter().any(|c| among.contains(c))
}

/// Say what a push of `changes` to `remote` loses about their stack.
///
/// A push sends trees and no graph (ADR-0035), so the remote diffs every change
/// from its own trunk, not from the change below it.
pub(crate) fn warn_of_push(graph: &SavedGraph, queue: &str, changes: &[ChangeId], remote: &str) {
    for change in changes {
        if let Some(below) = left_behind(graph, queue, change, changes) {
            eprintln!(
                "warning: a push does not carry stacks; pushing {change} also brings {remote} the \
                 edits of {below}, the change below it"
            );
        }
        if covered(graph, change, changes) {
            eprintln!(
                "warning: a push does not carry stacks; if a change above {change} edits the same \
                 lines, {remote} sees a conflict. To avoid that, push one submission per change, \
                 bottom first"
            );
        }
    }
}

/// The tree that landing `change` on `queue` diffs it from, for a change that
/// is stacked on another, and whether it is the change's own last landing.
/// `None` for any other change.
///
/// Before its first landing that is the tree it edits. After it, only what
/// changed since counts (ADR-0023). If the changes below moved since, the
/// landing is replayed onto what is below now, or their edits would look like
/// this change's.
pub(crate) fn stacked_base(
    repo: &Repository,
    log: &OpLog,
    registry: &QueueRegistry,
    queue: &str,
    change: &ChangeId,
) -> anyhow::Result<Option<(ObjectId, bool)>> {
    let graph = log.graph();
    let Some((node, base)) = graph.get(change).and_then(|n| Some((n, n.base()?))) else {
        return Ok(None);
    };
    let base_id = parse_id(base.as_str())?;
    let refs = log.refs_now();
    let landing = omoplata_work::find_landing(&refs, queue, change, |q| registry.get(q).is_some());
    let Some((name, tip)) = landing else {
        return Ok(Some((base_id, false)));
    };
    let tip = parse_id(tip.as_str())?;
    let then = node.landed.get(name).and_then(|l| l.base.as_ref());
    let Some(then) = then.filter(|then| *then != base) else {
        return Ok(Some((tip, true)));
    };
    let landed = tree_merge::rebase_tree(repo, &parse_id(then.as_str())?, &base_id, &tip)?;
    let landed = landed.map_err(|reason| {
        anyhow::anyhow!(
            "cannot tell what changed in {change} since it landed on {queue}, because the changes \
             below it moved: {reason}"
        )
    })?;
    Ok(Some((landed, true)))
}

/// What landing a change applies to the queue's head: the edit from `base` to
/// `content`. A file of `base` that `content` lacks is deleted if `held` has it.
pub(crate) struct LandingEdit {
    pub(crate) base: TreeFiles,
    pub(crate) content: TreeFiles,
    pub(crate) held: Option<ObjectId>,
}

/// The edit that lands `change` on `queue` when changes above it in its stack
/// are there already.
///
/// Those were made on top of `change`, and may replace or undo part of it.
/// Landing it as it stands would bring that part back. So both sides of `edit`
/// get the landed changes on top, and what lands is the difference `change`
/// makes below them (J7).
pub(crate) fn below_landed(
    repo: &Repository,
    log: &OpLog,
    registry: &QueueRegistry,
    queue: &str,
    change: &ChangeId,
    edit: LandingEdit,
) -> anyhow::Result<LandingEdit> {
    let (graph, refs) = (log.graph(), log.refs_now());
    let stack = graph.stack_names(change);
    let above = stack.iter().skip_while(|c| *c != change).skip(1);
    let landed: Vec<(&ChangeId, &CommitId, &CommitId)> = above
        .filter_map(|id| {
            let registered = |q: &str| registry.get(q).is_some();
            let (name, _) = omoplata_work::find_landing(&refs, queue, id, registered)?;
            let landed = graph.get(id)?.landed.get(name)?;
            Some((id, landed.base.as_ref()?, &landed.tip))
        })
        .collect();
    if landed.is_empty() {
        return Ok(edit);
    }

    // A file the change never held is in neither side, so it is not touched.
    let held = omoplata_work::tree_paths(repo, edit.held.as_ref())?;
    let mut base = edit.base;
    base.retain(|path, _| edit.content.contains_key(path) || held.contains(path));
    let mut sides = [build_tree(repo, &base)?, build_tree(repo, &edit.content)?];
    for (id, from, to) in landed {
        let (from, to) = (parse_id(from.as_str())?, parse_id(to.as_str())?);
        for side in &mut sides {
            let on_top = tree_merge::rebase_tree(repo, &from, side, &to)?;
            *side = on_top.map_err(|reason| {
                anyhow::anyhow!(
                    "cannot land {change} below {id}, which is on {queue} already: {reason}; \
                     nothing landed"
                )
            })?;
        }
    }
    let [base, content] = sides;
    Ok(LandingEdit {
        base: flatten_values(repo, &base)?,
        content: flatten_values(repo, &content)?,
        held: Some(base),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(names: &[&str]) -> Vec<ChangeId> {
        names.iter().map(|n| ChangeId::new(*n)).collect()
    }

    fn stack_log(stacks: &[&[&str]]) -> OpLog {
        let mut log = OpLog::new();
        for stack in stacks {
            let mut below = None;
            let after = stack
                .iter()
                .map(|n| StackEntry {
                    change: ChangeId::new(*n),
                    base: below.replace(CommitId::new(*n)),
                    tip: CommitId::new(*n),
                    source: None,
                })
                .collect();
            log.append(
                OpKind::Restack {
                    workspace: "w".into(),
                    verb: StackVerb::New {
                        change: ChangeId::new(stack[0]),
                    },
                    from: ChangeId::new(stack[0]),
                    to: ChangeId::new(stack[0]),
                    before: Vec::new(),
                    after,
                },
                None,
            );
        }
        log
    }

    #[test]
    fn changes_are_ordered_within_their_stacks_only() {
        let graph = stack_log(&[&["a", "b", "c"], &["x", "y"]]).graph();
        let mut changes = ids(&["c", "y", "solo", "a", "x", "b"]);
        order_by_stack(&graph, &mut changes);
        assert_eq!(changes, ids(&["a", "x", "solo", "b", "y", "c"]));
    }

    #[test]
    fn a_change_leaves_behind_only_an_unlanded_neighbor() {
        let mut log = stack_log(&[&["a", "b"]]);
        let (a, b) = (ChangeId::new("a"), ChangeId::new("b"));
        let left = |log: &OpLog, among: &[ChangeId]| left_behind(&log.graph(), "trunk", &b, among);
        assert_eq!(left(&log, &[]), Some(a.clone()));
        assert_eq!(left(&log, std::slice::from_ref(&a)), None);
        log.set_ref("public/trunk/a", Some(CommitId::new("a")), None);
        assert_eq!(left(&log, &[]), None);
        assert_eq!(left_behind(&log.graph(), "trunk", &a, &[]), None);
    }
}
