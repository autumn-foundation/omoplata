//! What `omo` must do to files, worked out without `omo`.
//!
//! A text file has [`SLOTS`] places to edit, kept apart by guard lines that no
//! step touches. Two edits therefore either hit the same slot or have unchanged
//! lines between them, and the right merge follows slot by slot. The model
//! never runs a diff, so it does not share a mistake with the merge it judges.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use smop::prelude::*;

use super::case::SLOTS;
use crate::git::{set_executable, symlink};

/// One file, as a tree records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub body: Body,
    pub exec: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Bytes(Vec<u8>),
    Link(String),
}

impl File {
    pub const fn bytes(bytes: Vec<u8>) -> Self {
        Self {
            body: Body::Bytes(bytes),
            exec: false,
        }
    }
}

/// The files of a tree, by path.
pub type Tree = BTreeMap<String, File>;

/// A text file: its slots, and whether it ends in a newline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub slots: [String; SLOTS],
    pub newline: bool,
}

impl Text {
    /// The text a file starts with.
    pub fn new(rust: bool, value: usize) -> Self {
        Self {
            slots: std::array::from_fn(|at| slot(rust, at, value)),
            newline: true,
        }
    }

    pub fn render(&self, rust: bool) -> Vec<u8> {
        let mut out: String = self
            .slots
            .iter()
            .enumerate()
            .flat_map(|(at, text)| [text.clone(), guard(rust, at)])
            .collect();
        if !self.newline {
            out.pop();
        }
        out.into_bytes()
    }

    /// Read a file [`render`](Self::render) wrote, whatever its slots hold now.
    pub fn parse(rust: bool, bytes: &[u8]) -> Option<Self> {
        let mut text = std::str::from_utf8(bytes).ok()?.to_owned();
        let newline = text.ends_with('\n');
        if !newline {
            text.push('\n');
        }
        let mut left = text.as_str();
        let mut slots: [String; SLOTS] = std::array::from_fn(|_| String::new());
        for (at, slot) in slots.iter_mut().enumerate() {
            let (before, after) = left.split_once(&guard(rust, at))?;
            before.clone_into(slot);
            left = after;
        }
        left.is_empty().then_some(Self { slots, newline })
    }
}

/// The fixed lines after slot `at`.
fn guard(rust: bool, at: usize) -> String {
    let line = |n| {
        if rust {
            format!("const GUARD_{at}_{n}: u32 = {n};\n")
        } else {
            format!("guard {at}.{n}\n")
        }
    };
    (0..3).map(line).collect()
}

/// The text of slot `at` for `value`: nothing, ordinary lines, or lines that are
/// easy to get wrong.
pub fn slot(rust: bool, at: usize, value: usize) -> String {
    if value == 0 {
        return String::new();
    }
    if rust {
        return format!("fn slot_{at}() -> usize {{\n    {value}\n}}\n");
    }
    match value {
        1 => "<<<<<<< ours\n".into(),
        2 => "=======\n".into(),
        3 => ">>>>>>> theirs\n".into(),
        4 => "<<<<<<< a\nx\n=======\ny\n>>>>>>> b\n".into(),
        5 => "carriage return\r\n".into(),
        6 => "\n".into(),
        7 => "nul-free but odd \u{feff}\u{2028}\n".into(),
        _ => format!("slot {at} is {value}\n"),
    }
}

pub fn is_rust(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|ext| ext == "rs")
}

/// Who wins where both sides changed a slot, for a conflict resolved by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Take {
    Onto,
    Mine,
}

/// What a three-way merge must come to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merged {
    /// Exactly this tree, and no conflict.
    Clean(Tree),
    /// A conflict that can be a value, and the tree after taking one side of
    /// every value.
    Values(Tree),
    /// Not clean, in a way that has no value: `omo` must refuse or carry it, but
    /// must not call it clean.
    Refused,
}

/// Merge the edit `base → mine` into `onto`.
pub fn merge(base: &Tree, onto: &Tree, mine: &Tree, take: Take) -> Merged {
    let paths: BTreeSet<&String> = base.keys().chain(onto.keys()).chain(mine.keys()).collect();
    let mut out = Tree::new();
    let mut values = false;
    for path in paths {
        let (b, o, m) = (base.get(path), onto.get(path), mine.get(path));
        let file = if let Some(winner) = three_way(&b, &o, &m) {
            winner.cloned()
        } else {
            let (Some(b), Some(o), Some(m)) = (b, o, m) else {
                return Merged::Refused;
            };
            let Some((file, conflict)) = merge_file(is_rust(path), b, o, m, take) else {
                return Merged::Refused;
            };
            values |= conflict;
            Some(file)
        };
        if let Some(file) = file {
            out.insert(path.clone(), file);
        }
    }
    if has_file_as_directory(&out) {
        return Merged::Refused;
    }
    if values {
        Merged::Values(out)
    } else {
        Merged::Clean(out)
    }
}

/// The three-way rule for a value that is taken whole; `None` is a conflict.
fn three_way<T: PartialEq + Copy>(base: &T, onto: &T, mine: &T) -> Option<T> {
    if onto == mine || base == mine {
        Some(*onto)
    } else if base == onto {
        Some(*mine)
    } else {
        None
    }
}

/// Merge one file all three sides have; the flag says that slots conflicted.
fn merge_file(rust: bool, b: &File, o: &File, m: &File, take: Take) -> Option<(File, bool)> {
    // A symlink has no executable bit to merge apart from its target.
    if [b, o, m].iter().any(|f| matches!(f.body, Body::Link(_))) {
        return None;
    }
    let exec = three_way(&b.exec, &o.exec, &m.exec)?;
    if let Some(body) = three_way(&&b.body, &&o.body, &&m.body) {
        let body = body.clone();
        return Some((File { body, exec }, false));
    }
    let (Body::Bytes(b), Body::Bytes(o), Body::Bytes(m)) = (&b.body, &o.body, &m.body) else {
        return None;
    };
    let (b, o, m) = (
        Text::parse(rust, b)?,
        Text::parse(rust, o)?,
        Text::parse(rust, m)?,
    );
    let mut conflict = false;
    let slots = std::array::from_fn(|at| {
        let (b, o, m) = (&b.slots[at], &o.slots[at], &m.slots[at]);
        three_way(&b, &o, &m)
            .unwrap_or_else(|| {
                conflict = true;
                match take {
                    Take::Onto => o,
                    Take::Mine => m,
                }
            })
            .clone()
    });
    let newline = three_way(&b.newline, &o.newline, &m.newline)?;
    let body = Body::Bytes(Text { slots, newline }.render(rust));
    Some((File { body, exec }, conflict))
}

/// Whether some path is both a file and the directory of another.
pub fn has_file_as_directory(tree: &Tree) -> bool {
    tree.keys().any(|path| {
        path.match_indices('/')
            .any(|(end, _)| tree.contains_key(&path[..end]))
    })
}

/// Whether the case's `.gitignore` covers `path`.
fn ignored(path: &str) -> bool {
    path.starts_with("build/") || Path::new(path).extension().is_some_and(|ext| ext == "log")
}

/// The files in `dir`, less the ignored ones.
pub fn read(dir: &Path) -> Result<Tree> {
    let mut tree = Tree::new();
    read_into(dir, "", &mut tree)?;
    Ok(tree)
}

fn read_into(dir: &Path, prefix: &str, tree: &mut Tree) -> Result<()> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let (at, kind) = (entry.path(), entry.file_type()?);
        let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if kind.is_dir() {
            read_into(&at, &format!("{path}/"), tree)?;
        } else if !ignored(&path) {
            let file = if kind.is_symlink() {
                let target = std::fs::read_link(&at)?;
                File {
                    body: Body::Link(target.to_string_lossy().into_owned()),
                    exec: false,
                }
            } else {
                File {
                    body: Body::Bytes(fs::read_bytes(&at)?),
                    exec: is_executable(&entry.metadata()?),
                }
            };
            tree.insert(path, file);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
const fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

/// Put `file` at `path` in `dir`, or remove what is there.
pub fn write(dir: &Path, path: &str, file: Option<&File>) -> Result<()> {
    let at = dir.join(path);
    if at.symlink_metadata().is_ok() {
        fs::remove(&at)?;
    }
    let Some(file) = file else {
        // Git and omo record no empty directories; leave none behind.
        for parent in at.ancestors().skip(1).take_while(|p| *p != dir) {
            if std::fs::remove_dir(parent).is_err() {
                break;
            }
        }
        return Ok(());
    };
    if let Some(parent) = at.parent() {
        fs::create_dir_all(parent)?;
    }
    match &file.body {
        Body::Bytes(bytes) => {
            fs::write_bytes(&at, bytes)?;
            set_executable(&at, file.exec)
        }
        Body::Link(target) => symlink(target, &at),
    }
}

/// Write all of `tree` to the new directory `dir`.
pub fn write_all(dir: &Path, tree: &Tree) -> Result<()> {
    fs::create_dir_all(dir)?;
    tree.iter()
        .try_for_each(|(path, file)| write(dir, path, Some(file)))
}

/// The paths where two trees differ, with what each side has, or `None`.
pub fn difference(expected: &Tree, actual: &Tree) -> Option<String> {
    let paths: BTreeSet<&String> = expected.keys().chain(actual.keys()).collect();
    let lines: Vec<String> = paths
        .into_iter()
        .filter(|path| expected.get(*path) != actual.get(*path))
        .map(|path| {
            format!(
                "{path}\n  expected {}\n  actual   {}\n",
                describe(expected.get(path)),
                describe(actual.get(path))
            )
        })
        .collect();
    (!lines.is_empty()).then(|| lines.concat())
}

fn describe(file: Option<&File>) -> String {
    match file {
        None => "no file".into(),
        Some(File { body, exec }) => {
            let exec = if *exec { "executable " } else { "" };
            match body {
                Body::Link(target) => format!("symlink to {target:?}"),
                Body::Bytes(bytes) => {
                    format!("{exec}{:?}", String::from_utf8_lossy(bytes))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, File)]) -> Tree {
        files
            .iter()
            .map(|(path, file)| ((*path).to_string(), file.clone()))
            .collect()
    }

    /// `a.txt` with value 9 everywhere, except as `edits` say.
    fn text(edits: &[(usize, usize)]) -> File {
        let mut text = Text::new(false, 9);
        for &(at, value) in edits {
            text.slots[at] = slot(false, at, value);
        }
        File::bytes(text.render(false))
    }

    fn merge_text(onto: File, mine: File, take: Take) -> Merged {
        let on = |file| tree(&[("a.txt", file)]);
        merge(&on(text(&[])), &on(onto), &on(mine), take)
    }

    #[test]
    fn every_slot_text_reads_back() {
        for rust in [false, true] {
            for value in 0..24 {
                let mut text = Text::new(rust, value);
                for newline in [true, false] {
                    text.newline = newline;
                    let bytes = text.render(rust);
                    assert_eq!(Text::parse(rust, &bytes).as_ref(), Some(&text));
                }
            }
        }
        assert_eq!(Text::parse(false, b"\0\xff"), None);
        assert_eq!(Text::parse(false, b"guard 0.0\n"), None);
    }

    #[test]
    fn different_slots_merge_and_the_same_slot_conflicts() {
        let both = tree(&[("a.txt", text(&[(0, 10), (3, 11)]))]);
        assert_eq!(
            merge_text(text(&[(0, 10)]), text(&[(3, 11)]), Take::Onto),
            Merged::Clean(both)
        );
        for (take, value) in [(Take::Onto, 10), (Take::Mine, 11)] {
            assert_eq!(
                merge_text(text(&[(1, 10)]), text(&[(1, 11)]), take),
                Merged::Values(tree(&[("a.txt", text(&[(1, value)]))]))
            );
        }
        let same = || text(&[(1, 10)]);
        assert_eq!(
            merge_text(same(), same(), Take::Onto),
            Merged::Clean(tree(&[("a.txt", same())]))
        );
    }

    #[test]
    fn the_executable_bit_merges_apart_from_the_content() {
        let mut exec = text(&[]);
        exec.exec = true;
        let mut both = text(&[(0, 10)]);
        both.exec = true;
        assert_eq!(
            merge_text(exec, text(&[(0, 10)]), Take::Onto),
            Merged::Clean(tree(&[("a.txt", both)]))
        );
    }

    #[test]
    fn what_no_value_can_hold_is_refused() {
        let base = tree(&[("a", File::bytes(vec![0, 1]))]);
        let edited = |n| tree(&[("a", File::bytes(vec![0, n]))]);
        let gone = Tree::new();
        for (onto, mine) in [
            (&edited(2), &edited(3)),
            (&gone, &edited(2)),
            (&edited(2), &gone),
        ] {
            assert_eq!(merge(&base, onto, mine, Take::Onto), Merged::Refused);
        }
        let as_dir = tree(&[("a/b", File::bytes(vec![1]))]);
        assert_eq!(
            merge(&gone, &base, &as_dir, Take::Onto),
            Merged::Refused,
            "a file against a directory"
        );
        assert_eq!(merge(&base, &base, &gone, Take::Onto), Merged::Clean(gone));
    }

    #[cfg(unix)]
    #[test]
    fn files_on_disk_read_back_without_the_ignored_ones() {
        let dir = fs::temp_dir().unwrap();
        let mut exec = File::bytes(b"#!/bin/sh\n".to_vec());
        exec.exec = true;
        let link = File {
            body: Body::Link("no/where".into()),
            exec: false,
        };
        let files = tree(&[("d/run", exec), ("link", link), ("é", text(&[]))]);
        write_all(dir.path(), &files).unwrap();
        fs::write_with_parents(dir.path().join("build/x"), "out").unwrap();
        fs::write_string(dir.path().join("x.log"), "out").unwrap();
        assert_eq!(difference(&files, &read(dir.path()).unwrap()), None);

        write(dir.path(), "d/run", None).unwrap();
        assert!(!dir.path().join("d").exists(), "no empty directory is left");
        let text = difference(&files, &read(dir.path()).unwrap()).unwrap();
        assert!(text.contains("d/run\n  expected executable") && text.contains("no file"));
    }
}
