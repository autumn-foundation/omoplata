//! `omo status` and `omo diff`: what a workspace changed against the base
//! landing would merge it from (ADR-0033).

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use omoplata_algebra::{diff, Doc, Patch};
use omoplata_store::{EntryKind, Object, ObjectId, Repository};
use omoplata_work::{
    workspace_changes, AuthoredBase, ChangeBase, FileChange, FileVersion, FirstSnapshot, OpLog,
    QueueRegistry, Workspace, WorkspaceChanges, WorkspaceRegistry,
};

use crate::{
    implied_workspace, oplog_path, queue_base_files, read_doc, resolve, resolve_workspace,
};

/// What a workspace's base is computed from.
struct Bases<'a> {
    repo: &'a Repository,
    queues: QueueRegistry,
    log: OpLog,
    queue: &'a str,
}

/// The tree a workspace is compared with.
struct Base {
    /// `None` is the empty tree: nothing had landed.
    tree: Option<ObjectId>,
    /// Trees the workspace had on disk, besides its tip.
    held: Vec<ObjectId>,
    /// Where the base comes from, for the status header.
    label: String,
}

impl<'a> Bases<'a> {
    fn load(repo: &'a Repository, queue: &'a str) -> anyhow::Result<Self> {
        let queues = QueueRegistry::load(QueueRegistry::path_in(repo))?;
        queues.resolve(queue)?;
        Ok(Self {
            repo,
            queues,
            log: OpLog::load(oplog_path(repo))?,
            queue,
        })
    }

    /// The base `omo land` would merge `ws`'s change from (ADR-0023).
    fn of(&self, ws: &Workspace) -> anyhow::Result<Base> {
        let refs = self.log.refs_now();
        let queue = self.queue;
        let is_registered = |q: &str| self.queues.get(q).is_some();
        if let ChangeBase::PriorLanding(landed) =
            omoplata_work::change_base(&refs, queue, &ws.change, is_registered)
        {
            let landed = parse_id(landed.as_str())?;
            return Ok(Base {
                tree: Some(landed.clone()),
                held: vec![landed],
                label: format!("this change's last landing on {queue}"),
            });
        }
        let (tree, label) = match self.log.authored_refs(ws.change.as_str()) {
            AuthoredBase::At(refs) => (
                self.head(&refs)?,
                format!("{queue} when this change was started"),
            ),
            // Nothing recorded yet: landing would start the change from here.
            AuthoredBase::Unrecorded => (self.head(&refs)?, format!("{queue} now")),
            AuthoredBase::Expired => (
                refs.get(ws.change.as_str())
                    .map(|tip| parse_id(tip.as_str()))
                    .transpose()?,
                "this change's last snapshot (its starting point expired from the op log)"
                    .to_owned(),
            ),
        };
        let held = match self.log.first_snapshot(ws.change.as_str()) {
            FirstSnapshot::At(first) => vec![parse_id(first.as_str())?],
            FirstSnapshot::Unrecorded => Vec::new(),
            // Which files the workspace held is lost. Listing one too many as
            // deleted is better than hiding a real deletion.
            FirstSnapshot::Expired => tree.iter().cloned().collect(),
        };
        Ok(Base { tree, held, label })
    }

    /// The queue's merged content under `refs`: its `reconciled/` head, or the
    /// overlay of its landed changes in a repository that has no such head.
    fn head(
        &self,
        refs: &std::collections::BTreeMap<String, omoplata_identity::CommitId>,
    ) -> anyhow::Result<Option<ObjectId>> {
        if let Some(tip) = refs.get(&format!("reconciled/{}", self.queue)) {
            return parse_id(tip.as_str()).map(Some);
        }
        let files = queue_base_files(self.repo, &self.queues, refs, self.queue, None)?;
        if files.is_empty() {
            return Ok(None);
        }
        Ok(Some(omoplata_work::build_tree(self.repo, &files)?))
    }

    fn changes(&self, ws: &Workspace, base: &Base) -> anyhow::Result<WorkspaceChanges> {
        let refs = self.log.refs_now();
        workspace_changes(
            self.repo,
            &ws.working_dir,
            refs.get(ws.change.as_str()),
            base.tree.as_ref(),
            &base.held,
        )
        .with_context(|| format!("reading workspace {}", ws.name))
    }
}

fn parse_id(id: &str) -> anyhow::Result<ObjectId> {
    id.parse()
        .map_err(|_| anyhow::anyhow!("{id} is not a valid object id"))
}

/// Run `print` on a locked stdout. A reader that stops early (`| head`) ends
/// the output, not the command.
fn to_stdout(print: impl FnOnce(&mut dyn Write) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    let done = print(&mut out).and_then(|()| Ok(out.flush()?));
    match done {
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        done => done,
    }
}

/// `omo status [path] [--workspace WS] [--queue Q]`.
pub(crate) fn cmd_status(
    path: Option<PathBuf>,
    workspace: Option<&str>,
    queue: &str,
) -> anyhow::Result<()> {
    let root = resolve(path)?;
    if !Repository::exists(&root) {
        println!(
            "{} is not an omoplata repository (run `omo init`).",
            root.display()
        );
        return Ok(());
    }
    let repo = Repository::open(&root)?;
    let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?;
    let bases = Bases::load(&repo, queue)?;
    let chosen = match workspace {
        Some(name) => Some(resolve_workspace(&reg, Some(name))?),
        None => implied_workspace(&reg)?,
    };
    let shown = chosen.map_or_else(|| reg.workspaces(), std::slice::from_ref);

    to_stdout(|out| {
        writeln!(out, "On omoplata repository at {}", repo.root().display())?;
        if shown.is_empty() {
            writeln!(
                out,
                "No workspaces registered (run `omo workspace add <name> <path>`)."
            )?;
        }
        for ws in shown {
            writeln!(out, "\nworkspace {} (change {})", ws.name, ws.change)?;
            if ws.working_dir.is_dir() {
                let base = bases.of(ws)?;
                write_status(out, &base.label, queue, &bases.changes(ws, &base)?)?;
            } else {
                writeln!(
                    out,
                    "working directory {} is missing",
                    ws.working_dir.display()
                )?;
            }
        }
        Ok(())
    })
}

fn write_status(
    out: &mut dyn Write,
    base: &str,
    queue: &str,
    found: &WorkspaceChanges,
) -> anyhow::Result<()> {
    writeln!(out, "base: {base}")?;
    for change in &found.changes {
        let letter = match (&change.old, &change.new) {
            (None, _) => 'A',
            (_, None) => 'D',
            _ => 'M',
        };
        let note = kind_note(change).map_or_else(String::new, |k| format!(" ({k})"));
        writeln!(out, "  {letter} {}{note}", change.path)?;
    }
    match found.changes.len() {
        0 => writeln!(out, "no changes")?,
        n => writeln!(out, "{n} changed file(s)")?,
    }
    if found.unrecorded {
        writeln!(
            out,
            "The working copy has edits that are not in a snapshot yet (`omo stack` records them)."
        )?;
    }
    if !found.never_held.is_empty() {
        writeln!(
            out,
            "{} file(s) on {queue} were never in this workspace, so they are not shown as deleted.",
            found.never_held.len()
        )?;
    }
    Ok(())
}

/// `omo diff [--workspace WS] [--queue Q]`.
pub(crate) fn cmd_diff_workspace(
    repo: Option<PathBuf>,
    workspace: Option<&str>,
    queue: &str,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?;
    let ws = resolve_workspace(&reg, workspace)?;
    let bases = Bases::load(&repo, queue)?;
    let found = bases.changes(ws, &bases.of(ws)?)?;
    to_stdout(|out| {
        for change in &found.changes {
            write_file_diff(out, &repo, change)?;
        }
        Ok(())
    })
}

fn write_file_diff(
    out: &mut dyn Write,
    repo: &Repository,
    change: &FileChange,
) -> anyhow::Result<()> {
    let header = |side: &str, version: &Option<FileVersion>| {
        version.as_ref().map_or_else(
            || "/dev/null".to_owned(),
            |_| format!("{side}/{}", change.path),
        )
    };
    writeln!(out, "--- {}", header("a", &change.old))?;
    writeln!(out, "+++ {}", header("b", &change.new))?;
    if let Some(kind) = kind_note(change) {
        writeln!(out, "kind: {kind}")?;
    }
    let (old, new) = (content(repo, &change.old)?, content(repo, &change.new)?);
    match (text(&old), text(&new)) {
        (Some(old), Some(new)) => write_text_diff(out, old, new),
        _ if old == new => Ok(()),
        _ => Ok(writeln!(out, "Binary files differ")?),
    }
}

/// What the line diff cannot show: a changed entry kind, or the kind of a new
/// entry that is not a plain file. The words are those `omo cat` prints.
fn kind_note(change: &FileChange) -> Option<String> {
    let new = change.new.as_ref()?.kind;
    match &change.old {
        Some(old) if old.kind != new => Some(format!("{} to {}", old.kind.as_str(), new.as_str())),
        None if !matches!(new, EntryKind::Blob | EntryKind::Tree) => Some(new.as_str().to_owned()),
        _ => None,
    }
}

/// The bytes of one side, conflicts rendered as markers; an absent file or an empty directory has none.
fn content(repo: &Repository, version: &Option<FileVersion>) -> anyhow::Result<Vec<u8>> {
    Ok(match version {
        Some(v) => match repo.read_object(&v.id)? {
            Object::Blob(blob) => blob.bytes().to_vec(),
            Object::Conflict(term) => term.render().into_bytes(),
            Object::Tree(_) => Vec::new(),
        },
        None => Vec::new(),
    })
}

/// `bytes` as text, or `None` for binary content (a NUL byte or not UTF-8).
fn text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|t| !t.contains('\0'))
}

/// Diff only the lines between the common start and end: the line diff takes
/// time and memory proportional to the product of the two lengths.
fn write_text_diff(out: &mut dyn Write, old: &str, new: &str) -> anyhow::Result<()> {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.split('\n').collect(), new.split('\n').collect());
    let start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let end = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let middle = |lines: &[&str]| {
        let lines = &lines[start..lines.len() - end];
        Doc::from_lines(lines.iter().map(|l| (*l).to_owned()).collect())
    };
    write_hunks(out, &diff(&middle(&old), &middle(&new)), start)
}

/// `omo diff <base> <target>`: compare two files.
pub(crate) fn cmd_diff_files(base: &Path, target: &Path) -> anyhow::Result<()> {
    let patch = diff(&read_doc(base)?, &read_doc(target)?);
    to_stdout(|out| write_hunks(out, &patch, 0))
}

/// Write `patch` unified-style without context, its line numbers moved down by
/// the `skipped` equal lines before it.
fn write_hunks(out: &mut dyn Write, patch: &Patch, skipped: usize) -> anyhow::Result<()> {
    let (mut inserted, mut removed) = (0, 0);
    for hunk in patch.hunks() {
        let base_line = skipped + hunk.base_start + 1;
        writeln!(
            out,
            "@@ -{base_line},{} +{},{} @@",
            hunk.remove.len(),
            base_line + inserted - removed,
            hunk.insert.len()
        )?;
        for line in &hunk.remove {
            writeln!(out, "-{line}")?;
        }
        for line in &hunk.insert {
            writeln!(out, "+{line}")?;
        }
        inserted += hunk.insert.len();
        removed += hunk.remove.len();
    }
    Ok(())
}
