//! `omo absorb`: move edits to the changes below that they belong to (§5.9,
//! ADR-0035).
//!
//! An edit inside a Rust definition belongs to the last change of the stack that
//! touched that definition. Any other edit belongs to the change that wrote the
//! lines it replaces, or the lines on both sides of an insertion. What belongs
//! to no single change stays where it is, with the reason.
//!
//! An edit is only moved if it merges cleanly into every change from its owner
//! up. The absorbing change's own tree stays the working copy, byte for byte, so
//! absorb never alters the files on disk; it only changes which change an edit
//! is part of.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::PathBuf;

use omoplata_algebra::{FileTerm, Hunk};
use omoplata_drivers::merge_terms;
use omoplata_identity::{extract_definitions, parses_cleanly, CommitId, DefinitionKind};
use omoplata_store::{Object, ObjectId, Repository};
use omoplata_work::{
    build_tree, flatten_values, term_object, QueueRegistry, StackEntry, StackVerb, TreeFile,
    TreeFiles,
};

use crate::changes::{line_hunks, parse_id, text};
use crate::stack::{find, finish, floor, has_landed, ready, transact};
use crate::{exit, resolve};

/// An edit and where it goes.
struct Edit {
    path: String,
    /// The first line it replaces, counted from 1.
    line: usize,
    /// The definition it is in, if that decided its place.
    definition: Option<String>,
    /// The position of the change it goes to, or why it stays.
    place: Result<usize, String>,
}

/// `omo absorb [change...] [--all]`.
pub(crate) fn cmd_absorb(
    repo: Option<PathBuf>,
    targets: &[String],
    all: bool,
    workspace: Option<&str>,
    queue: &str,
) -> anyhow::Result<i32> {
    let repo = Repository::open(resolve(repo)?)?;
    let (edits, entries, at) = transact(&repo, |tx| {
        let ready = ready(tx, workspace)?;
        let (at, entries) = (ready.at, ready.entries.clone());
        let current = &entries[at];
        anyhow::ensure!(
            at > 0,
            "{} is at the bottom of its stack; there is no change below to absorb edits into \
             (nothing was moved)",
            current.change
        );
        let named = targets
            .iter()
            .map(|t| find(&entries, t))
            .collect::<anyhow::Result<Vec<usize>>>()?;
        if let Some(i) = named.iter().find(|i| **i >= at) {
            anyhow::bail!(
                "{} is not below {}; absorb moves edits down (nothing was moved)",
                entries[*i].change,
                current.change
            );
        }
        let before = if all {
            entries[at - 1].tip.clone()
        } else if let Some(before) = &ready.recorded_over {
            before.clone()
        } else {
            anyhow::bail!(
                "the working copy has no edits since the last snapshot. Pass --all to absorb \
                 every edit in {} (nothing was moved)",
                current.change
            );
        };

        let graph = tx.log.graph();
        let queues = QueueRegistry::load(QueueRegistry::path_in(&repo))?;
        let mut trees = vec![load(&repo, &floor(tx, queue, &entries[0])?)?];
        for entry in &entries[..at] {
            trees.push(load(&repo, &entry.tip)?);
        }
        let stack = Below {
            repo: &repo,
            trees,
            allowed: entries[..at]
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    if !named.is_empty() && !named.contains(&i) {
                        Err(format!("it belongs to {}, which was not named", e.change))
                    } else if has_landed(&graph, &queues, &e.change) {
                        Err(format!("it belongs to {}, which has landed", e.change))
                    } else {
                        Ok(())
                    }
                })
                .collect(),
        };
        let (old, new) = (load(&repo, &before)?, load(&repo, &current.tip)?);
        let (tips, edits) = stack.absorb(&old, &new)?;
        if edits.iter().any(|e| e.place.is_ok()) {
            let after = with_tips(&entries, &tips);
            let verb = StackVerb::Absorb {
                from: current.change.clone(),
            };
            let to = current.change.clone();
            finish(tx, ready, verb, to, after)?;
        }
        Ok((edits, entries, at))
    })?;

    for (i, entry) in entries[..at].iter().enumerate() {
        for edit in edits.iter().filter(|e| e.place == Ok(i)) {
            println!("absorbed into {}: {}", entry.change, edit.describe());
        }
    }
    for edit in &edits {
        if let Err(reason) = &edit.place {
            println!(
                "left in {}: {}: {reason}",
                entries[at].change,
                edit.describe()
            );
        }
    }
    if !edits.iter().any(|e| e.place.is_ok()) {
        println!("nothing was moved");
    }
    Ok(exit::OK)
}

impl Edit {
    fn describe(&self) -> String {
        let within = self
            .definition
            .as_ref()
            .map_or_else(String::new, |d| format!(" ({d})"));
        format!("{}:{}{within}", self.path, self.line)
    }
}

/// `entries` with the changes below the absorbing one at `tips`.
fn with_tips(entries: &[StackEntry], tips: &[CommitId]) -> Vec<StackEntry> {
    let mut after = entries.to_vec();
    for i in 0..=tips.len() {
        let base = match i {
            0 => entries[0].base.clone(),
            _ => Some(tips[i - 1].clone()),
        };
        let tip = tips.get(i).unwrap_or(&entries[i].tip).clone();
        if after[i].base != base || after[i].tip != tip {
            after[i].base = base;
            after[i].tip = tip;
            after[i].source = None;
        }
    }
    after
}

fn load(repo: &Repository, tree: &CommitId) -> anyhow::Result<TreeFiles> {
    Ok(flatten_values(repo, &parse_id(tree.as_str())?)?)
}

/// The changes below the absorbing one.
struct Below<'a> {
    repo: &'a Repository,
    /// What the bottom change edits, then each change's tree, bottom first.
    trees: Vec<TreeFiles>,
    /// Whether each change may take an edit, or why not.
    allowed: Vec<Result<(), String>>,
}

/// One file in the working copy and in the trees below.
struct FileEdit<'a> {
    path: &'a str,
    old: &'a str,
    new: &'a str,
    /// Its text in each of [`Below::trees`]; `None` if it is not there as text.
    below: &'a [Option<String>],
}

impl Below<'_> {
    /// Place every edit `old -> new`. Returns the new tips of the changes below
    /// and the edits.
    fn absorb(
        &self,
        old: &TreeFiles,
        new: &TreeFiles,
    ) -> anyhow::Result<(Vec<CommitId>, Vec<Edit>)> {
        let mut trees = self.trees[1..].to_vec();
        let mut edits = Vec::new();
        let paths: BTreeMap<&String, ()> = old.keys().chain(new.keys()).map(|p| (p, ())).collect();
        for path in paths.into_keys() {
            let (was, is) = (old.get(path), new.get(path));
            if was == is {
                continue;
            }
            let texts = match self.edited_texts(was, is)? {
                Ok(texts) => texts,
                Err(reason) => {
                    edits.push(Edit {
                        path: path.clone(),
                        line: 1,
                        definition: None,
                        place: Err(reason.to_owned()),
                    });
                    continue;
                }
            };
            let below = self
                .trees
                .iter()
                .map(|tree| self.text_of(tree.get(path)))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let file = FileEdit {
                path,
                old: &texts.0,
                new: &texts.1,
                below: &below,
            };
            let (placed, moved) = self.place(&file)?;
            for (tree, text) in trees.iter_mut().zip(moved) {
                if let (Some(text), Some(file)) = (text, tree.get_mut(path)) {
                    let (kind, object) = term_object(file.kind, FileTerm::from_text(&text));
                    let id = self.repo.write_object(&object)?;
                    *file = TreeFile { kind, id };
                }
            }
            edits.extend(placed);
        }
        let tips = trees
            .iter()
            .map(|files| -> anyhow::Result<CommitId> {
                let tree: ObjectId = build_tree(self.repo, files)?;
                Ok(CommitId::new(tree.to_string()))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok((tips, edits))
    }

    /// Both sides of an edited file as text, or why its edits cannot be split.
    fn edited_texts(
        &self,
        was: Option<&TreeFile>,
        is: Option<&TreeFile>,
    ) -> anyhow::Result<Result<(String, String), &'static str>> {
        let (Some(was), Some(is)) = (was, is) else {
            return Ok(Err(if was.is_none() {
                "it is a new file"
            } else {
                "the whole file was deleted"
            }));
        };
        if was.kind.is_conflicted() || is.kind.is_conflicted() {
            return Ok(Err("it carries conflict values"));
        }
        if was.kind != is.kind {
            return Ok(Err("the kind of file changed"));
        }
        Ok(match (self.text_of(Some(was))?, self.text_of(Some(is))?) {
            (Some(was), Some(is)) => Ok((was, is)),
            _ => Err("it is not a text file"),
        })
    }

    /// The content of a regular file without conflicts, if it is text.
    fn text_of(&self, file: Option<&TreeFile>) -> anyhow::Result<Option<String>> {
        let regular = |f: &&TreeFile| f.kind.is_regular_file() && !f.kind.is_conflicted();
        let Some(file) = file.filter(regular) else {
            return Ok(None);
        };
        Ok(match self.repo.read_object(&file.id)? {
            Object::Blob(blob) => text(blob.bytes()).map(str::to_owned),
            _ => None,
        })
    }

    /// Place the edits of one file, and give its new text in each change below
    /// that gets one.
    fn place(&self, file: &FileEdit<'_>) -> anyhow::Result<(Vec<Edit>, Vec<Option<String>>)> {
        let (old, new): (Vec<&str>, Vec<&str>) = (
            file.old.split('\n').collect(),
            file.new.split('\n').collect(),
        );
        let hunks = line_hunks(&old, &new);
        let owners = Owners::of(file, &old);
        let mut edits: Vec<Edit> = Vec::new();
        let mut shift = 0_isize;
        for hunk in &hunks {
            let start = hunk.base_start.saturating_add_signed(shift);
            shift += hunk.insert.len() as isize - hunk.remove.len() as isize;
            let (definition, owner) = owners.owner(hunk, start..start + hunk.insert.len());
            let place = owner.and_then(|i| self.allowed[i].clone().map(|()| i));
            edits.push(Edit {
                path: file.path.to_owned(),
                line: hunk.base_start + 1,
                definition,
                place,
            });
        }

        // Usually they all fit. If not, take them one at a time and leave the
        // ones that do not.
        let all: Vec<usize> = (0..edits.len())
            .filter(|i| edits[*i].place.is_ok())
            .collect();
        if let Some(moved) = self.transport(file, &old, &hunks, &edits, &all)? {
            return Ok((edits, moved));
        }
        let mut kept = Vec::new();
        let mut moved = vec![None; self.allowed.len()];
        for i in all {
            kept.push(i);
            match self.transport(file, &old, &hunks, &edits, &kept)? {
                Some(texts) => moved = texts,
                None => {
                    kept.pop();
                    edits[i].place = Err("it does not apply cleanly to the change it \
                                          belongs to"
                        .to_owned());
                }
            }
        }
        Ok((edits, moved))
    }

    /// The file in each change below with the edits `chosen` in their places, or
    /// `None` if one does not merge cleanly. A change that gets none is `None`
    /// in the list.
    fn transport(
        &self,
        file: &FileEdit<'_>,
        old: &[&str],
        hunks: &[Hunk],
        edits: &[Edit],
        chosen: &[usize],
    ) -> anyhow::Result<Option<Vec<Option<String>>>> {
        let mut out = Vec::new();
        let base = FileTerm::from_text(file.old);
        for (at, here) in file.below[1..].iter().enumerate() {
            let due: Vec<&Hunk> = chosen
                .iter()
                .filter(|i| edits[**i].place.as_ref().is_ok_and(|owner| *owner <= at))
                .map(|i| &hunks[*i])
                .collect();
            if due.is_empty() {
                out.push(None);
                continue;
            }
            let Some(here) = here else {
                return Ok(None);
            };
            let edited = apply(old, &due);
            if here == file.old {
                out.push(Some(edited));
                continue;
            }
            let (ours, theirs) = (FileTerm::from_text(here), FileTerm::from_text(&edited));
            let merge = merge_terms(file.path, &base, &ours, &theirs)?;
            if merge.fresh > 0 || merge.merged.is_conflicted() {
                return Ok(None);
            }
            out.push(Some(merge.merged.render()));
        }
        Ok(Some(out))
    }
}

/// `old` with `hunks` applied; they are in order and do not overlap.
fn apply(old: &[&str], hunks: &[&Hunk]) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut at = 0;
    for hunk in hunks {
        out.extend(&old[at..hunk.base_start]);
        out.extend(hunk.insert.iter().map(String::as_str));
        at = hunk.support().end;
    }
    out.extend(&old[at..]);
    out.join("\n")
}

/// A Rust definition that is not a container of others.
struct Def {
    /// Kind and qualified name, such as `fn Q::pop`.
    key: String,
    /// Its lines, counted from 0.
    lines: Range<usize>,
    text: String,
}

/// The definitions in `source` other than `impl`, `trait` and `mod` blocks, or
/// `None` if it does not parse or two have the same name.
fn definitions(source: &str) -> Option<Vec<Def>> {
    if !parses_cleanly(source).unwrap_or(false) {
        return None;
    }
    let line_of = |at: usize| source[..at].matches('\n').count();
    let mut defs: Vec<Def> = extract_definitions(source)
        .ok()?
        .into_iter()
        .filter(|d| {
            !matches!(
                d.kind,
                DefinitionKind::Impl | DefinitionKind::Trait | DefinitionKind::Module
            )
        })
        .map(|d| Def {
            key: format!("{} {}", d.kind.label(), d.path),
            lines: line_of(d.byte_range.start)..line_of(d.byte_range.end) + 1,
            text: source[d.byte_range].to_owned(),
        })
        .collect();
    defs.sort_by(|a, b| a.key.cmp(&b.key));
    let unique = defs.windows(2).all(|w| w[0].key != w[1].key);
    unique.then_some(defs)
}

fn def<'d>(defs: &'d [Def], key: &str) -> Option<&'d Def> {
    defs.iter().find(|d| d.key == key)
}

/// Which change below wrote what in one file.
struct Owners {
    /// Per line of the file: the position of the change that wrote it, or the
    /// reason it is none of them.
    lines: Vec<Result<usize, &'static str>>,
    /// The definitions before and after the edit, and in each tree below. `None`
    /// if the file is not Rust or cannot be told apart by definition.
    defs: Option<FileDefs>,
}

struct FileDefs {
    old: Vec<Def>,
    new: Vec<Def>,
    below: Vec<Vec<Def>>,
}

const NOT_IN_STACK: &str = "no change below wrote what it edits";
const OWN: &str = "it edits what this change wrote";

impl Owners {
    fn of(file: &FileEdit<'_>, old: &[&str]) -> Self {
        // Follow every line up from the bottom change's base.
        let mut lines: Vec<Result<usize, &'static str>> = Vec::new();
        let mut prev: Vec<&str> = Vec::new();
        for i in 0..=file.below.len() {
            let writer = match i.checked_sub(1) {
                None => Err(NOT_IN_STACK),
                Some(i) if i + 1 == file.below.len() => Err(OWN),
                Some(i) => Ok(i),
            };
            let next: Vec<&str> = match file.below.get(i) {
                Some(text) => text.iter().flat_map(|t| t.split('\n')).collect(),
                None => old.to_vec(),
            };
            let mut writers = Vec::with_capacity(next.len());
            let mut at = 0;
            for hunk in line_hunks(&prev, &next) {
                writers.extend_from_slice(&lines[at..hunk.base_start]);
                writers.extend(hunk.insert.iter().map(|_| writer));
                at = hunk.support().end;
            }
            writers.extend_from_slice(&lines[at..]);
            (lines, prev) = (writers, next);
        }

        let rust = std::path::Path::new(file.path)
            .extension()
            .is_some_and(|e| e == "rs");
        let below = || {
            let each = file.below.iter();
            each.map(|text| {
                text.as_ref()
                    .map_or_else(|| Some(Vec::new()), |t| definitions(t))
            })
            .collect::<Option<Vec<_>>>()
        };
        let defs = rust
            .then(|| {
                Some(FileDefs {
                    old: definitions(file.old)?,
                    new: definitions(file.new)?,
                    below: below()?,
                })
            })
            .flatten();
        Self { lines, defs }
    }

    /// The definition that decides about `hunk`, if one does, and the position of
    /// the change `hunk` belongs to or why there is none. `inserted` are the
    /// lines it has in the new file.
    fn owner(
        &self,
        hunk: &Hunk,
        inserted: Range<usize>,
    ) -> (Option<String>, Result<usize, String>) {
        if let Some(defs) = &self.defs {
            let around = defs.around(hunk);
            let around_is_kept = around.is_none_or(|d| def(&defs.new, &d.key).is_some());
            let added = defs
                .new
                .iter()
                .find(|d| inserted.contains(&d.lines.start) && def(&defs.old, &d.key).is_none());
            if let Some(added) = added.filter(|_| around_is_kept) {
                return (None, Err(format!("it adds {}", added.key)));
            }
            if let Some(around) = around {
                let owner = defs.last_change_of(around).map_err(str::to_owned);
                return (Some(around.key.clone()), owner);
            }
        }
        (None, self.writer(hunk).map_err(str::to_owned))
    }

    /// The change that wrote the lines `hunk` replaces, or those around it.
    fn writer(&self, hunk: &Hunk) -> Result<usize, &'static str> {
        let touched = if hunk.remove.is_empty() {
            hunk.base_start.saturating_sub(1)..(hunk.base_start + 1).min(self.lines.len())
        } else {
            hunk.support()
        };
        let mut writers = self.lines[touched].iter();
        let first = *writers.next().unwrap_or(&Err(NOT_IN_STACK));
        if writers.all(|w| *w == first) {
            first
        } else {
            Err("the lines around it come from more than one change")
        }
    }
}

impl FileDefs {
    /// The innermost definition that `hunk` is inside of. Lines added right
    /// before or after a definition are not inside it.
    fn around(&self, hunk: &Hunk) -> Option<&Def> {
        let support = hunk.support();
        let inside = |d: &&Def| {
            if support.is_empty() {
                d.lines.start < support.start && support.start < d.lines.end
            } else {
                d.lines.start <= support.start && support.end <= d.lines.end
            }
        };
        self.old.iter().filter(inside).min_by_key(|d| d.lines.len())
    }

    /// The last change below that changed the text of `d`.
    fn last_change_of(&self, d: &Def) -> Result<usize, &'static str> {
        let text = |defs: &[Def]| def(defs, &d.key).map(|d| d.text.clone());
        let top = self.below.len() - 1;
        if text(&self.below[top]).as_ref() != Some(&d.text) {
            return Err(OWN);
        }
        (1..=top)
            .rev()
            .find(|i| text(&self.below[*i]) != text(&self.below[*i - 1]))
            .map(|i| i - 1)
            .ok_or(NOT_IN_STACK)
    }
}
