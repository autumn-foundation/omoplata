//! `omo dup`: likely duplicate work (§5.7). Between workspaces it compares only
//! the definitions each one newly wrote (ADR-0038); given files, everything in
//! them.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Context;
use omoplata_identity::ChangeId;
use omoplata_sem::{
    duplicate_work, find_duplicates, new_definitions, Embedder, FileEdit, NewDefinition,
    DEFAULT_DIM, IN_FLIGHT_DIM,
};
use omoplata_store::{EntryKind, Object, ObjectId, Repository};
use omoplata_work::stats::{FlagEvent, FlagSide};
use omoplata_work::{
    copied_from, diff_trees, FileChange, FileVersion, OpLog, Workspace, WorkspaceRegistry,
};

use crate::changes::{parse_id, text, to_stdout, Base, Bases};
use crate::{embed_corpus, oplog_path, resolve, stats, with_embedder};

/// `omo dup <file.rs>...`: every pair of similar definitions in `files`.
pub(crate) fn cmd_dup_files(files: &[PathBuf], threshold: f32, real: bool) -> anyhow::Result<()> {
    with_embedder(real, DEFAULT_DIM, |embedder| {
        let (corpus, labels) = embed_corpus(embedder, files)?;
        let dups = find_duplicates(&corpus, threshold);
        to_stdout(|out| {
            if dups.is_empty() {
                writeln!(out, "no likely duplicate definitions")?;
            }
            for (i, j, score) in dups {
                writeln!(out, "{score:.2}  {} ~ {}", labels[i], labels[j])?;
            }
            Ok(())
        })
    })
}

/// One side of a [`Flag`].
struct Side {
    workspace: String,
    /// The change of the workspace's stack that has the definition.
    change: ChangeId,
    /// Whether that is the change the workspace is on.
    current: bool,
    definition: NewDefinition,
}

/// Two workspaces that seem to have written the same thing.
struct Flag<'a> {
    left: &'a Side,
    right: &'a Side,
    score: f32,
}

impl Flag<'_> {
    /// The flag as the trial records it (ADR-0036).
    fn event(&self) -> FlagEvent {
        let side = |side: &Side| FlagSide {
            change: side.change.to_string(),
            path: side.definition.path.clone(),
            definition: side.definition.def.path.clone(),
        };
        FlagEvent::new(side(self.left), side(self.right), self.score)
    }
}

/// `omo dup [--queue Q]`: definitions that two workspaces both newly wrote.
pub(crate) fn cmd_dup_workspaces(
    repo: Option<PathBuf>,
    queue: &str,
    threshold: f32,
    real: bool,
) -> anyhow::Result<()> {
    let repo = Repository::open(resolve(repo)?)?;
    let reg = WorkspaceRegistry::load(WorkspaceRegistry::path_in(&repo))?;
    let bases = Bases::load(&repo, queue)?;
    let log = OpLog::load(oplog_path(&repo))?;
    with_embedder(real, IN_FLIGHT_DIM, |embedder| {
        let mut sides: Vec<Vec<Side>> = Vec::new();
        for ws in reg.workspaces() {
            if ws.working_dir.is_dir() {
                sides.push(written_in(&repo, &bases, &log, ws, embedder, threshold)?);
            } else {
                eprintln!(
                    "note: skipped workspace {}: its working directory {} is missing",
                    ws.name,
                    ws.working_dir.display()
                );
            }
        }
        let definitions: Vec<Vec<NewDefinition>> = sides
            .iter()
            .map(|s| s.iter().map(|side| side.definition.clone()).collect())
            .collect();
        let flags: Vec<Flag<'_>> = duplicate_work(&definitions, threshold)
            .into_iter()
            .map(|d| Flag {
                left: &sides[d.left.0][d.left.1],
                right: &sides[d.right.0][d.right.1],
                score: d.score,
            })
            .collect();
        eprintln!(
            "compared {} new definition(s) in {} workspace(s)",
            definitions.iter().map(Vec::len).sum::<usize>(),
            definitions.len()
        );
        let events: Vec<FlagEvent> = flags.iter().map(Flag::event).collect();
        stats::record_flags(&repo, &events);
        to_stdout(|out| write_flags(out, &flags, &events))
    })
}

/// `events` has the event of each flag, in the same order.
fn write_flags(
    out: &mut dyn Write,
    flags: &[Flag<'_>],
    events: &[FlagEvent],
) -> anyhow::Result<()> {
    if flags.is_empty() {
        writeln!(out, "no likely duplicate definitions")?;
    }
    for (Flag { left, right, score }, event) in flags.iter().zip(events) {
        let id = stats::short(&event.id);
        writeln!(
            out,
            "{score:.2}  {} ~ {}  [{id}]",
            label(left),
            label(right)
        )?;
    }
    Ok(())
}

/// `workspace alice (src/lib.rs:Foo::load)`, with the change if it is another
/// one of the workspace's stack.
fn label(side: &Side) -> String {
    let change = if side.current {
        String::new()
    } else {
        format!(", change {}", side.change)
    };
    format!(
        "workspace {}{change} ({}:{})",
        side.workspace, side.definition.path, side.definition.def.path
    )
}

/// What `ws` newly wrote: its working copy, and the other changes of its stack.
fn written_in(
    repo: &Repository,
    bases: &Bases<'_>,
    log: &OpLog,
    ws: &Workspace,
    embedder: &dyn Embedder,
    threshold: f32,
) -> anyhow::Result<Vec<Side>> {
    let (mut sides, mut changes) = (Vec::new(), 0);
    let mut add = |change: &ChangeId, base: &Base, files: &[FileChange]| -> anyhow::Result<()> {
        if base.expired {
            eprintln!(
                "note: where {change} started has expired from the op log, so only its edits \
                 since its last snapshot are compared"
            );
        }
        // A workspace started from someone's change holds their definitions too.
        let copied = copied_from(log, change)
            .map(|tree| parse_id(tree.as_str()))
            .transpose()?;
        let edits = rust_edits(repo, files, base.tree.as_ref(), copied.as_ref())?;
        let written = new_definitions(embedder, &edits, threshold)?;
        changes += 1;
        sides.extend(written.into_iter().map(|definition| Side {
            definition: NewDefinition {
                change: changes,
                ..definition
            },
            workspace: ws.name.clone(),
            change: change.clone(),
            current: *change == ws.change,
        }));
        Ok(())
    };

    let base = bases.of(&ws.change)?;
    add(&ws.change, &base, &bases.changes(ws, &base)?.changes)?;
    for entry in log.graph().stack_of(&ws.change) {
        if entry.change != ws.change {
            let base = bases.of(&entry.change)?;
            let tip = parse_id(entry.tip.as_str())?;
            let files = diff_trees(repo, base.tree.as_ref(), Some(&tip))?;
            add(&entry.change, &base, &files)?;
        }
    }
    Ok(sides)
}

/// The Rust files among `files`, the change's differences from `base`, with
/// their text before and after.
///
/// `copied` is one more tree the change started from. What it has and `base` has
/// not is included even if the change dropped it, because a definition may have
/// moved from there.
fn rust_edits(
    repo: &Repository,
    files: &[FileChange],
    base: Option<&ObjectId>,
    copied: Option<&ObjectId>,
) -> anyhow::Result<Vec<FileEdit>> {
    // Path to the versions before and the version after.
    let mut versions: BTreeMap<&str, (Vec<&FileVersion>, Option<&FileVersion>)> = files
        .iter()
        .map(|f| (f.path.as_str(), (f.old.iter().collect(), f.new.as_ref())))
        .collect();
    let copied = match copied {
        Some(copied) => diff_trees(repo, Some(copied), base)?,
        None => Vec::new(),
    };
    for theirs in &copied {
        // A path that is not in `files` is as `base` has it.
        let ours = theirs.new.as_ref();
        let (old, _) = versions
            .entry(&theirs.path)
            .or_insert_with(|| (ours.into_iter().collect(), ours));
        old.extend(&theirs.old);
    }
    let rust = versions.into_iter().filter(|(p, _)| p.ends_with(".rs"));
    rust.map(|(path, (old, new))| {
        let old = old.into_iter().map(|v| source(repo, v));
        Ok(FileEdit {
            path: path.to_owned(),
            old: old
                .filter_map(Result::transpose)
                .collect::<Result<_, _>>()?,
            new: new.map(|v| source(repo, v)).transpose()?.flatten(),
        })
    })
    .collect()
}

/// The text of a source file. `None` for anything else, and for a file with
/// conflicts: both sides of one are other people's work.
fn source(repo: &Repository, version: &FileVersion) -> anyhow::Result<Option<String>> {
    if !matches!(version.kind, EntryKind::Blob | EntryKind::Executable) {
        return Ok(None);
    }
    let object = repo
        .read_object(&version.id)
        .with_context(|| format!("reading {}", version.id))?;
    Ok(match object {
        Object::Blob(blob) => text(blob.bytes()).map(str::to_owned),
        Object::Tree(_) | Object::Conflict(_) => None,
    })
}
