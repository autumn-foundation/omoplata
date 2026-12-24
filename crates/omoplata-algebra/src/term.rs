//! Files that hold conflicts as **values** (design doc §5.4,
//! ADR-0032).
//!
//! A [`FileTerm`] is a file as a sequence of [`FileLine`]s, each either a line
//! of text or a whole [`ConflictTerm`]. Whether a file is conflicted is a fact
//! about this structure, never about what its text looks like: a test fixture
//! that contains `<<<<<<<` is a file of text lines and carries nothing.
//!
//! The structure has three written forms:
//!
//! * **storage** ([`FileTerm::to_storage`]) — every line carries a one-byte
//!   tag, so content can never be read as structure. This is what the object
//!   store holds;
//! * **working copy** ([`FileTerm::render`]) — the familiar marker blocks, for
//!   people and tools to edit. Markers are lengthened when the file's own text
//!   already contains a marker of the usual length, and
//!   [`FileTerm::reread`] turns the edited text back into a term;
//! * **exchange** ([`FileTerm::to_exchange`]) — marker blocks for the merge
//!   drivers, with marker-like *text* lines escaped so that every marker a
//!   driver sees is a real one.
//!
//! `verus/omoplata_conflict_term_model.rs` proves the properties the rest of
//! the system relies on (V1-V6); the tests below check them on this code.

use std::fmt::Write as _;

/// The usual length of a conflict marker.
const MARKER_LEN: usize = 7;

/// Starts an escaped text line in the exchange form (after its indentation).
/// A private-use character, so it is inert inside the comments and string
/// literals where marker-like text can occur in a file that parses.
const ESCAPE: char = '\u{E000}';

/// Starts a line that stands for a whole conflict value in the exchange form.
const TOKEN: char = '\u{E001}';

/// One line of a file, or one conflict standing where lines would.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FileLine {
    /// A line of text, without its `\n`.
    Text(String),
    /// An unresolved conflict.
    Conflict(Box<ConflictTerm>),
}

/// An unresolved three-way conflict.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConflictTerm {
    /// The common ancestor's lines, when known. A value whose sides were
    /// edited by hand in a working copy may have lost it.
    pub base: Option<Vec<FileLine>>,
    /// The left side (in a queue head, the landed mainline).
    pub left: Vec<FileLine>,
    /// The right side (in a queue head, the incoming change).
    pub right: Vec<FileLine>,
}

/// A file whose conflicts are values rather than text.
///
/// Lines are split and joined on `\n` exactly as in [`Doc`](crate::Doc), so a
/// file without conflicts round-trips byte for byte.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct FileTerm {
    lines: Vec<FileLine>,
    /// The marker length of the working copy this was read from, when its text
    /// alone would now give a shorter one. Reading that copy again needs it.
    /// Never the length of a marker-like text line, and always `None` for a
    /// file without conflicts.
    written_len: Option<usize>,
}

/// Why a written form could not be read back as a [`FileTerm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TermError {
    /// The marker blocks are nested wrongly, unterminated, or stray.
    #[error("malformed conflict markers")]
    Markers,
    /// The storage form is not one [`FileTerm::to_storage`] produces.
    #[error("malformed conflict storage: {0}")]
    Storage(&'static str),
}

/// The four kinds of marker line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    Start,
    Base,
    Sep,
    End,
}

/// The kind and length of the marker `line` would be, whatever its length:
/// optional indentation, a run of one marker character, then nothing or (except
/// for the separator) a space and a label.
fn marker_shape(line: &str) -> Option<(Marker, usize)> {
    let t = line.trim();
    let c = t.chars().next()?;
    let kind = match c {
        '<' => Marker::Start,
        '|' => Marker::Base,
        '=' => Marker::Sep,
        '>' => Marker::End,
        _ => return None,
    };
    let rest = t.trim_start_matches(c);
    let len = t.len() - rest.len();
    let labelled = kind != Marker::Sep && rest.starts_with(' ');
    (rest.is_empty() || labelled).then_some((kind, len))
}

fn text_lines(text: &str) -> Vec<FileLine> {
    text.split('\n')
        .map(|l| FileLine::Text(l.to_owned()))
        .collect()
}

/// Visit every text line, including those inside conflicts and their bases.
fn each_text<'a>(lines: &'a [FileLine], f: &mut impl FnMut(&'a str)) {
    for line in lines {
        match line {
            FileLine::Text(t) => f(t),
            FileLine::Conflict(c) => {
                if let Some(base) = &c.base {
                    each_text(base, f);
                }
                each_text(&c.left, f);
                each_text(&c.right, f);
            }
        }
    }
}

/// How one written form spells the marker lines and the text lines.
struct Spelling {
    len: usize,
    escape: bool,
}

impl Spelling {
    fn write(&self, lines: &[FileLine], out: &mut Vec<String>) {
        for line in lines {
            match line {
                FileLine::Text(t) if self.escape => out.push(escape(t)),
                FileLine::Text(t) => out.push(t.clone()),
                FileLine::Conflict(c) => {
                    out.push(format!("{} left", "<".repeat(self.len)));
                    self.write(&c.left, out);
                    out.push("=".repeat(self.len));
                    self.write(&c.right, out);
                    out.push(format!("{} right", ">".repeat(self.len)));
                }
            }
        }
    }
}

/// Whether the exchange form must escape this text line. Deliberately wider
/// than any driver's idea of a marker (any label, any suffix).
fn needs_escape(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with(ESCAPE)
        || t.starts_with(TOKEN)
        || ["<<<<<<<", "|||||||", "=======", ">>>>>>>"]
            .iter()
            .any(|m| t.starts_with(m))
}

fn escape(line: &str) -> String {
    if !needs_escape(line) {
        return line.to_owned();
    }
    let indent = line.len() - line.trim_start().len();
    format!("{}{ESCAPE}{}", &line[..indent], &line[indent..])
}

fn unescape(line: &str) -> String {
    let t = line.trim_start();
    let indent = line.len() - t.len();
    t.strip_prefix(ESCAPE).map_or_else(
        || line.to_owned(),
        |rest| format!("{}{rest}", &line[..indent]),
    )
}

/// What a line of a marked-up text is.
enum Lexed {
    Marker {
        kind: Marker,
        /// Indentation found before the marker (it belongs to the first line
        /// of each side; see [`FileTerm::from_exchange`]).
        indent: String,
    },
    Line(FileLine),
}

/// A conflict being read: the section lines go to, and the finished ones.
struct Open {
    indent: String,
    section: Marker,
    left: Vec<FileLine>,
    base: Option<Vec<FileLine>>,
    right: Vec<FileLine>,
}

/// Read marker blocks, nested to any depth, out of lexed lines.
fn read_blocks(lines: impl Iterator<Item = Lexed>) -> Result<Vec<FileLine>, TermError> {
    let mut top = Vec::new();
    let mut stack: Vec<Open> = Vec::new();
    for lexed in lines {
        let line = match lexed {
            Lexed::Marker {
                kind: Marker::Start,
                indent,
            } => {
                stack.push(Open {
                    indent,
                    section: Marker::Start,
                    left: Vec::new(),
                    base: None,
                    right: Vec::new(),
                });
                continue;
            }
            Lexed::Marker { kind, .. } => {
                let open = stack.last_mut().ok_or(TermError::Markers)?;
                match (open.section, kind) {
                    (Marker::Start, Marker::Base) => open.base = Some(Vec::new()),
                    (Marker::Start | Marker::Base, Marker::Sep) => {}
                    (Marker::Sep, Marker::End) => {
                        let done = stack.pop().ok_or(TermError::Markers)?;
                        push(&mut top, &mut stack, done.finish());
                        continue;
                    }
                    _ => return Err(TermError::Markers),
                }
                open.section = kind;
                continue;
            }
            Lexed::Line(line) => line,
        };
        push(&mut top, &mut stack, line);
    }
    if stack.is_empty() {
        Ok(top)
    } else {
        Err(TermError::Markers)
    }
}

fn push(top: &mut Vec<FileLine>, stack: &mut [Open], line: FileLine) {
    match stack.last_mut() {
        None => top.push(line),
        Some(open) => match open.section {
            Marker::Base => open.base.get_or_insert_with(Vec::new).push(line),
            Marker::Sep => open.right.push(line),
            Marker::Start | Marker::End => open.left.push(line),
        },
    }
}

impl Open {
    fn finish(mut self) -> FileLine {
        if !self.indent.is_empty() {
            for side in [
                Some(&mut self.left),
                self.base.as_mut(),
                Some(&mut self.right),
            ] {
                if let Some(FileLine::Text(first)) = side.and_then(|s| s.first_mut()) {
                    if !first.starts_with(char::is_whitespace) {
                        first.insert_str(0, &self.indent);
                    }
                }
            }
        }
        FileLine::Conflict(Box::new(ConflictTerm {
            base: self.base,
            left: self.left,
            right: self.right,
        }))
    }
}

impl ConflictTerm {
    /// Whether both sides are the same as `other`'s. Bases are ignored at
    /// every depth: a base explains a value, it does not identify it.
    #[must_use]
    pub fn same_sides(&self, other: &Self) -> bool {
        same_lines(&self.left, &other.left) && same_lines(&self.right, &other.right)
    }
}

/// Whether two runs of lines are the same but for the bases of conflicts.
#[must_use]
pub fn same_lines(a: &[FileLine], b: &[FileLine]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|pair| match pair {
            (FileLine::Text(a), FileLine::Text(b)) => a == b,
            (FileLine::Conflict(a), FileLine::Conflict(b)) => a.same_sides(b),
            _ => false,
        })
}

/// The conflicts among `lines`, without those nested in them.
fn conflicts_in(lines: &[FileLine]) -> impl Iterator<Item = &ConflictTerm> {
    lines.iter().filter_map(|l| match l {
        FileLine::Conflict(c) => Some(&**c),
        FileLine::Text(_) => None,
    })
}

/// Add `level` and every conflict nested in it to `out`.
fn add_nested<'a>(level: &[&'a ConflictTerm], out: &mut Vec<&'a ConflictTerm>) {
    for c in level {
        out.push(c);
        for lines in [Some(&c.left), Some(&c.right), c.base.as_ref()] {
            let inner: Vec<_> = conflicts_in(lines.map_or(&[], Vec::as_slice)).collect();
            add_nested(&inner, out);
        }
    }
}

/// Give every conflict in `lines` that lacks a base, at any depth, the base of
/// the conflict it was read back from.
///
/// `level` holds the conflicts expected here, in order. A conflict that is not
/// among them is looked up in `all`, since resolving a conflict to one side
/// brings the conflicts nested in that side up a level. Failing that, it is an
/// edited version of the one in its place, if `level` still lines up.
fn restore_bases(lines: &mut [FileLine], level: &[&ConflictTerm], all: &[&ConflictTerm]) {
    let aligned = conflicts_in(lines).count() == level.len();
    let conflicts = lines.iter_mut().filter_map(|l| match l {
        FileLine::Conflict(c) => Some(c),
        FileLine::Text(_) => None,
    });
    for (i, c) in conflicts.enumerate() {
        // Two conflicts may have equal sides and different bases, so the one
        // in the same place comes first.
        let here = level.get(i).filter(|_| aligned);
        let source = here
            .filter(|k| k.same_sides(c))
            .or_else(|| level.iter().find(|k| k.same_sides(c)))
            .or_else(|| all.iter().find(|k| k.base.is_some() && k.same_sides(c)))
            .or(here);
        let (left, right) = source.map_or_else(Default::default, |k| {
            (
                conflicts_in(&k.left).collect::<Vec<_>>(),
                conflicts_in(&k.right).collect::<Vec<_>>(),
            )
        });
        restore_bases(&mut c.left, &left, all);
        restore_bases(&mut c.right, &right, all);
        match &mut c.base {
            Some(base) => restore_bases(base, &[], all),
            None => c.base = source.and_then(|k| k.base.clone()),
        }
    }
}

impl FileTerm {
    /// A file holding exactly `text`. Total: whatever the text looks like, the
    /// result carries no conflict.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        Self::from_lines(text_lines(text))
    }

    /// A file from its lines.
    #[must_use]
    pub const fn from_lines(lines: Vec<FileLine>) -> Self {
        Self {
            lines,
            written_len: None,
        }
    }

    /// The file's lines, in order.
    #[must_use]
    pub fn lines(&self) -> &[FileLine] {
        &self.lines
    }

    /// The conflicts the file carries, in order. A conflict nested in another's
    /// side is part of that side, not a separate entry.
    pub fn conflicts(&self) -> impl Iterator<Item = &ConflictTerm> {
        conflicts_in(&self.lines)
    }

    /// Whether the file carries any conflict.
    #[must_use]
    pub fn is_conflicted(&self) -> bool {
        self.conflicts().next().is_some()
    }

    /// Replace the `index`-th conflict with `lines` (none removes it),
    /// touching nothing else. `None` if there is no such conflict.
    #[must_use]
    pub fn replace_conflict(&self, index: usize, lines: Vec<FileLine>) -> Option<Self> {
        let at = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matches!(l, FileLine::Conflict(_)))
            .nth(index)?
            .0;
        let mut out = self.lines.clone();
        out.splice(at..=at, lines);
        Some(Self::from_lines(out))
    }

    // -- working copy -------------------------------------------------------

    /// The marker length [`render`](Self::render) uses: the one the file was
    /// last written with if that is still longer than needed, or else the
    /// first length from seven up that no text line could be mistaken for.
    #[must_use]
    pub fn marker_len(&self) -> usize {
        self.written_len.unwrap_or_else(|| self.needed_len())
    }

    fn needed_len(&self) -> usize {
        let mut taken = std::collections::BTreeSet::new();
        each_text(&self.lines, &mut |t| {
            taken.extend(marker_shape(t).map(|(_, len)| len));
        });
        (MARKER_LEN..)
            .find(|len| !taken.contains(len))
            .unwrap_or(MARKER_LEN)
    }

    /// The file as text, with each conflict as a marker block. For a file
    /// without conflicts this is exactly its text.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = Vec::with_capacity(self.lines.len());
        Spelling {
            len: self.marker_len(),
            escape: false,
        }
        .write(&self.lines, &mut out);
        out.join("\n")
    }

    /// Read `edited`, a working copy of this file after someone edited it.
    ///
    /// Only markers of the length [`render`](Self::render) used count, so the
    /// file's own marker-like text stays text. Conflicts whose block is gone
    /// are resolved. A surviving conflict keeps its base when its sides are
    /// unchanged, or when no conflict was added or removed. The result keeps
    /// that length, so reading `edited` again gives the same file.
    ///
    /// # Errors
    ///
    /// [`TermError::Markers`] when the remaining markers do not form blocks,
    /// which is how a half-finished resolution looks.
    pub fn reread(&self, edited: &str) -> Result<Self, TermError> {
        if !self.is_conflicted() || edited == self.render() {
            return Ok(if self.is_conflicted() {
                self.clone()
            } else {
                Self::from_text(edited)
            });
        }
        let len = self.marker_len();
        let mut out = Self::from_lines(read_blocks(edited.split('\n').map(
            |l| match marker_shape(l) {
                // `render` never indents a marker; versions before ADR-0032
                // left the indentation of a side's first line on it.
                Some((kind, n)) if n == len => Lexed::Marker {
                    kind,
                    indent: l[..l.len() - l.trim_start().len()].to_owned(),
                },
                _ => Lexed::Line(FileLine::Text(l.to_owned())),
            },
        ))?);
        let level: Vec<&ConflictTerm> = self.conflicts().collect();
        let mut all = Vec::new();
        add_nested(&level, &mut all);
        restore_bases(&mut out.lines, &level, &all);
        if out.is_conflicted() && out.needed_len() != len {
            out.written_len = Some(len);
        }
        Ok(out)
    }

    /// Take the base of every conflict that lacks one, at any depth, from a
    /// conflict in `known`, or nested in one, with the same sides.
    pub fn adopt_bases(&mut self, known: &[&ConflictTerm]) {
        let mut all = Vec::new();
        add_nested(known, &mut all);
        restore_bases(&mut self.lines, &[], &all);
    }

    // -- exchange with merge drivers ----------------------------------------

    /// The file for a merge driver: conflicts as ordinary marker blocks and
    /// every marker-like text line escaped, so all markers present are real.
    #[must_use]
    pub fn to_exchange(&self) -> String {
        let mut out = Vec::with_capacity(self.lines.len());
        Spelling {
            len: MARKER_LEN,
            escape: true,
        }
        .write(&self.lines, &mut out);
        out.join("\n")
    }

    /// Read a driver's output back.
    ///
    /// Indentation in front of a start marker is moved onto the first line of
    /// each side, where a structural driver cut it from.
    ///
    /// # Errors
    ///
    /// [`TermError::Markers`] when the markers do not form blocks or carry
    /// anything but the kernel's own labels (text after an end marker would
    /// otherwise be lost). The caller falls back to a merge that keeps values
    /// atomic.
    pub fn from_exchange(text: &str) -> Result<Self, TermError> {
        Self::read_exchange(text, &[])
    }

    /// The file for a **line** merge: each conflict becomes one line naming its
    /// place in `table` (added there if no entry has the same sides), so a line
    /// merge can move or drop a conflict but never tear it.
    #[must_use]
    pub fn to_tokens(&self, table: &mut Vec<ConflictTerm>) -> String {
        let lines: Vec<String> = self
            .lines
            .iter()
            .map(|line| match line {
                FileLine::Text(t) => escape(t),
                FileLine::Conflict(c) => {
                    let at = table
                        .iter()
                        .position(|k| k.same_sides(c))
                        .unwrap_or_else(|| {
                            table.push((**c).clone());
                            table.len() - 1
                        });
                    format!("{TOKEN}{at}")
                }
            })
            .collect();
        lines.join("\n")
    }

    /// Read back a line merge of [`to_tokens`](Self::to_tokens) texts.
    ///
    /// # Errors
    ///
    /// As [`from_exchange`](Self::from_exchange), or when a token names no
    /// entry of `table`.
    pub fn from_tokens(text: &str, table: &[ConflictTerm]) -> Result<Self, TermError> {
        Self::read_exchange(text, table)
    }

    fn read_exchange(text: &str, table: &[ConflictTerm]) -> Result<Self, TermError> {
        let lexed: Vec<Lexed> = text
            .split('\n')
            .map(|line| {
                let t = line.trim_start();
                let kind = match t {
                    crate::CONFLICT_START => Some(Marker::Start),
                    "||||||| base" => Some(Marker::Base),
                    crate::CONFLICT_SEP => Some(Marker::Sep),
                    crate::CONFLICT_END => Some(Marker::End),
                    _ => None,
                };
                if let Some(kind) = kind {
                    return Ok(Lexed::Marker {
                        kind,
                        indent: line[..line.len() - t.len()].to_owned(),
                    });
                }
                if let Some(at) = t.strip_prefix(TOKEN) {
                    return at
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| table.get(i))
                        .map(|c| Lexed::Line(FileLine::Conflict(Box::new(c.clone()))))
                        .ok_or(TermError::Markers);
                }
                if needs_escape(line) && !t.starts_with(ESCAPE) {
                    return Err(TermError::Markers);
                }
                Ok(Lexed::Line(FileLine::Text(unescape(line))))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self::from_lines(read_blocks(lexed.into_iter())?))
    }

    // -- storage ------------------------------------------------------------

    /// The canonical storage form. One record per line, each starting with a
    /// tag: a space for text, `<` to open a conflict, `|` before its base when
    /// known, `=` before its right side, `>` to close it. A first record of `#`
    /// and a number gives the marker length, when it is not the one the text
    /// needs.
    #[must_use]
    pub fn to_storage(&self) -> String {
        fn write(lines: &[FileLine], out: &mut String) {
            for line in lines {
                match line {
                    FileLine::Text(t) => {
                        let _ = writeln!(out, " {t}");
                    }
                    FileLine::Conflict(c) => {
                        out.push_str("<\n");
                        write(&c.left, out);
                        if let Some(base) = &c.base {
                            out.push_str("|\n");
                            write(base, out);
                        }
                        out.push_str("=\n");
                        write(&c.right, out);
                        out.push_str(">\n");
                    }
                }
            }
        }
        let mut out = String::new();
        if let Some(len) = self.written_len {
            let _ = writeln!(out, "#{len}");
        }
        write(&self.lines, &mut out);
        out
    }

    /// Read the storage form.
    ///
    /// # Errors
    ///
    /// [`TermError::Storage`] for anything [`to_storage`](Self::to_storage)
    /// does not produce for a conflicted file. A file without conflicts is
    /// refused too: it is stored as plain bytes, and one meaning must have one
    /// address.
    pub fn from_storage(text: &str) -> Result<Self, TermError> {
        let body = text
            .strip_suffix('\n')
            .ok_or(TermError::Storage("missing final newline"))?;
        let (written_len, body) = match body.strip_prefix('#') {
            None => (None, body),
            Some(rest) => {
                let (len, body) = rest
                    .split_once('\n')
                    .ok_or(TermError::Storage("no conflict in a conflict object"))?;
                let parsed = len.parse().ok().filter(|n: &usize| n.to_string() == len);
                let len = parsed.ok_or(TermError::Storage("bad marker length"))?;
                (Some(len), body)
            }
        };
        let lexed: Vec<Lexed> = body
            .split('\n')
            .map(|record| {
                let marker = |kind| {
                    Ok(Lexed::Marker {
                        kind,
                        indent: String::new(),
                    })
                };
                match record {
                    "<" => marker(Marker::Start),
                    "|" => marker(Marker::Base),
                    "=" => marker(Marker::Sep),
                    ">" => marker(Marker::End),
                    _ => record
                        .strip_prefix(' ')
                        .map(|t| Lexed::Line(FileLine::Text(t.to_owned())))
                        .ok_or(TermError::Storage("unknown record tag")),
                }
            })
            .collect::<Result<_, _>>()?;
        let mut term = Self::from_lines(
            read_blocks(lexed.into_iter())
                .map_err(|_| TermError::Storage("unbalanced conflict records"))?,
        );
        if !term.is_conflicted() {
            return Err(TermError::Storage("no conflict in a conflict object"));
        }
        if let Some(len) = written_len {
            let mut taken = false;
            each_text(&term.lines, &mut |t| {
                taken |= marker_shape(t).is_some_and(|(_, n)| n == len);
            });
            if taken || len <= term.needed_len() {
                return Err(TermError::Storage("bad marker length"));
            }
            term.written_len = written_len;
        }
        Ok(term)
    }
}

/// Render lines of a side as text lines, conflicts nested in it as marker
/// blocks of length `marker_len`.
#[must_use]
pub fn render_side(lines: &[FileLine], marker_len: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    Spelling {
        len: marker_len,
        escape: false,
    }
    .write(lines, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn text(lines: &[&str]) -> Vec<FileLine> {
        lines
            .iter()
            .map(|l| FileLine::Text((*l).to_owned()))
            .collect()
    }

    fn conflict(base: Option<&[&str]>, left: &[&str], right: &[&str]) -> FileLine {
        FileLine::Conflict(Box::new(ConflictTerm {
            base: base.map(text),
            left: text(left),
            right: text(right),
        }))
    }

    fn file(parts: Vec<Vec<FileLine>>) -> FileTerm {
        FileTerm::from_lines(parts.concat())
    }

    const LOOKALIKE: &str = "a\n<<<<<<< left\nb\n=======\nc\n>>>>>>> right\nd\n";

    #[test]
    fn text_that_looks_like_a_conflict_is_text() {
        let f = FileTerm::from_text(LOOKALIKE);
        assert!(!f.is_conflicted());
        assert_eq!(f.render(), LOOKALIKE);
        assert_eq!(FileTerm::from_exchange(&f.to_exchange()).unwrap(), f);
        assert!(!f.to_exchange().lines().any(|l| l.starts_with("<<<<<<<")));
        assert_eq!(f.reread(LOOKALIKE).unwrap(), f);
    }

    #[test]
    fn a_conflict_renders_with_the_usual_markers() {
        let f = file(vec![
            text(&["a"]),
            vec![conflict(Some(&["b"]), &["l"], &["r"])],
            text(&[""]),
        ]);
        assert_eq!(
            f.render(),
            "a\n<<<<<<< left\nl\n=======\nr\n>>>>>>> right\n"
        );
        assert_eq!(f.reread(&f.render()).unwrap(), f);
    }

    #[test]
    fn markers_grow_past_marker_like_text() {
        let f = file(vec![
            text(&["Title", "=======", "<<<<<<<< eight"]),
            vec![conflict(None, &[">>>>>>>"], &["r"])],
        ]);
        assert_eq!(f.marker_len(), 9);
        // An edit elsewhere keeps both the conflict and the look-alikes.
        let edited = f.render().replace("Title", "Heading");
        let back = f.reread(&edited).unwrap();
        assert_eq!(back.conflicts().count(), 1);
        assert!(f
            .conflicts()
            .next()
            .unwrap()
            .same_sides(back.conflicts().next().unwrap()));
        // Resolving it leaves only text, look-alikes included.
        let resolved = "Title\n=======\n<<<<<<<< eight\n>>>>>>>";
        assert_eq!(f.reread(resolved).unwrap(), FileTerm::from_text(resolved));
    }

    #[test]
    fn a_half_finished_resolution_is_an_error_not_a_resolution() {
        let f = file(vec![vec![conflict(None, &["l"], &["r"])]]);
        for broken in [
            "<<<<<<< left\nl\n=======\nr",
            "l\n=======\nr\n>>>>>>> right",
            "l\n=======\nr",
            "<<<<<<< left\nl\n>>>>>>> right",
        ] {
            assert_eq!(f.reread(broken), Err(TermError::Markers), "{broken}");
        }
    }

    /// A conflict whose left side is a conflict with its own base.
    fn nested() -> (FileLine, FileLine) {
        let inner = conflict(Some(&["ib"]), &["il"], &["ir"]);
        let outer = FileLine::Conflict(Box::new(ConflictTerm {
            base: Some(text(&["ob"])),
            left: vec![inner.clone()],
            right: text(&["or"]),
        }));
        (inner, outer)
    }

    #[test]
    fn reread_keeps_the_bases_of_nested_conflicts() {
        let (_, outer) = nested();
        let f = file(vec![vec![outer.clone()], text(&["tail"])]);
        let back = f.reread(&f.render().replace("tail", "new tail")).unwrap();
        assert_eq!(back, file(vec![vec![outer.clone()], text(&["new tail"])]));
        // An edit to the outer conflict leaves the inner one alone.
        let back = f.reread(&f.render().replace("or", "edited")).unwrap();
        let (FileLine::Conflict(was), FileLine::Conflict(now)) = (&outer, &back.lines()[0]) else {
            panic!("the conflict is gone: {back:?}");
        };
        assert_eq!((&now.base, &now.left), (&was.base, &was.left));
    }

    #[test]
    fn taking_the_side_of_a_nested_conflict_exposes_the_inner_one_whole() {
        let (inner, outer) = nested();
        let f = file(vec![vec![outer], text(&["tail"])]);
        let taken = file(vec![vec![inner], text(&["tail"])]);
        assert_eq!(f.reread(&taken.render()).unwrap(), taken);
    }

    #[test]
    fn adopt_bases_reaches_nested_conflicts() {
        let (inner, outer) = nested();
        let f = file(vec![vec![outer]]);
        let known: Vec<&ConflictTerm> = f.conflicts().collect();
        let mut back = FileTerm::from_exchange(&f.to_exchange()).unwrap();
        back.adopt_bases(&known);
        assert_eq!(back, f);
        // A carried conflict inside a fresh one is found as well.
        let fresh = file(vec![vec![FileLine::Conflict(Box::new(ConflictTerm {
            base: None,
            left: text(&["new"]),
            right: vec![inner.clone()],
        }))]]);
        let mut back = FileTerm::from_exchange(&fresh.to_exchange()).unwrap();
        back.adopt_bases(&known);
        assert_eq!(back, fresh);
    }

    #[test]
    fn removing_the_text_that_lengthened_the_markers_changes_nothing_else() {
        let f = file(vec![
            text(&["Title", "======="]),
            vec![conflict(Some(&["b"]), &["l"], &["r"])],
        ]);
        let edited = f.render().replace("=======\n<", "<");
        let once = f.reread(&edited).unwrap();
        assert!(once.is_conflicted());
        assert_eq!(once.render(), edited);
        assert_eq!(once.reread(&edited).unwrap(), once);
        // The length survives storage, and has one stored form.
        let stored = once.to_storage();
        assert_eq!(FileTerm::from_storage(&stored).unwrap(), once);
        // Once nothing needs it, the usual length is not recorded.
        let plain = file(vec![vec![conflict(None, &["l"], &["r"])]]);
        assert!(plain.to_storage().starts_with("<\n"));
        assert_eq!(once.reread("done").unwrap(), FileTerm::from_text("done"));
    }

    #[test]
    fn storage_refuses_a_marker_length_it_would_not_write() {
        let body = "<\n l\n=\n r\n>\n";
        assert!(FileTerm::from_storage(&format!("#8\n{body}")).is_ok());
        for head in ["#7", "#6", "#08", "#+8", "#", "#x"] {
            let stored = format!("{head}\n{body}");
            assert!(FileTerm::from_storage(&stored).is_err(), "{head}");
        }
        assert!(FileTerm::from_storage(&format!("#8\n ========\n{body}")).is_err());
        assert!(FileTerm::from_storage(&format!("{body}#8\n")).is_err());
    }

    #[test]
    fn reread_keeps_the_base_of_an_edited_conflict() {
        let f = file(vec![vec![
            conflict(Some(&["b1"]), &["l1"], &["r1"]),
            conflict(Some(&["b2"]), &["l2"], &["r2"]),
        ]]);
        let bases = |f: &FileTerm| -> Vec<Option<Vec<FileLine>>> {
            f.conflicts().map(|c| c.base.clone()).collect()
        };
        let edited = f.reread(&f.render().replace("r2", "r2, edited")).unwrap();
        assert_eq!(bases(&edited), [Some(text(&["b1"])), Some(text(&["b2"]))]);
        // The first is resolved: the second is still recognized by its sides.
        let one = f.replace_conflict(0, text(&["l1"])).unwrap();
        let back = f.reread(&one.render()).unwrap();
        assert_eq!(bases(&back), [Some(text(&["b2"]))]);
    }

    #[test]
    fn empty_sides_and_blank_lines_stay_distinct_in_storage() {
        let gone = file(vec![vec![conflict(None, &[], &["r"])]]);
        let blank = file(vec![vec![conflict(None, &[""], &["r"])]]);
        let empty_base = file(vec![vec![conflict(Some(&[]), &[], &["r"])]]);
        for f in [&gone, &blank, &empty_base] {
            assert_eq!(&FileTerm::from_storage(&f.to_storage()).unwrap(), f);
        }
        assert_ne!(gone.to_storage(), blank.to_storage());
        assert_ne!(gone.to_storage(), empty_base.to_storage());
    }

    #[test]
    fn storage_refuses_what_it_never_writes() {
        for bad in [
            "",
            " a",
            " a\n",
            "<\n=\n",
            "x\n",
            ">\n",
            "<\n=\n>\n>\n",
            "<\n>\n",
        ] {
            assert!(
                matches!(FileTerm::from_storage(bad), Err(TermError::Storage(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn exchange_moves_indentation_onto_the_sides() {
        let f = FileTerm::from_exchange(
            "impl Q {\n    <<<<<<< left\nfn a() {}\n=======\nfn b() {}\n>>>>>>> right\n}",
        )
        .unwrap();
        let c = f.conflicts().next().unwrap();
        assert_eq!(c.left, text(&["    fn a() {}"]));
        assert_eq!(c.right, text(&["    fn b() {}"]));
    }

    #[test]
    fn exchange_refuses_text_swallowed_by_an_end_marker() {
        let text = "<<<<<<< left\na\n=======\nb\n>>>>>>> right fn next() {}";
        assert_eq!(FileTerm::from_exchange(text), Err(TermError::Markers));
    }

    #[test]
    fn exchange_reads_a_diff3_base() {
        let f =
            FileTerm::from_exchange("<<<<<<< left\na\n||||||| base\no\n=======\nb\n>>>>>>> right")
                .unwrap();
        assert_eq!(f.conflicts().next().unwrap().base, Some(text(&["o"])));
    }

    #[test]
    fn replace_conflict_leaves_the_others_alone() {
        let f = file(vec![
            text(&["a"]),
            vec![conflict(None, &["l"], &["r"])],
            text(&["m"]),
            vec![conflict(None, &["x"], &["y"])],
        ]);
        let out = f.replace_conflict(1, text(&["x"])).unwrap();
        assert_eq!(out.lines()[..3], f.lines()[..3]);
        assert_eq!(out.conflicts().count(), 1);
        assert_eq!(f.replace_conflict(0, vec![]).unwrap().lines().len(), 3);
        assert!(f.replace_conflict(2, vec![]).is_none());
    }

    /// Text lines biased towards everything that could be taken for structure.
    fn line() -> impl Strategy<Value = String> {
        prop_oneof![
            Just(String::new()),
            "[a-c]{1,3}",
            "[ \t]{0,2}(<{6,9}|>{6,9}|={6,9}|[|]{6,9})( left| right| base| x)?\r?",
            "[ ]{0,2}[\u{E000}\u{E001}]{1,3}[<>=|0-9]{0,8}",
        ]
    }

    fn lines(depth: u32) -> BoxedStrategy<Vec<FileLine>> {
        let leaf = line().prop_map(FileLine::Text);
        if depth == 0 {
            return prop::collection::vec(leaf, 0..4).boxed();
        }
        let side = lines(depth - 1);
        let term =
            (prop::option::of(side.clone()), side.clone(), side).prop_map(|(base, left, right)| {
                FileLine::Conflict(Box::new(ConflictTerm { base, left, right }))
            });
        prop::collection::vec(prop_oneof![3 => leaf, 1 => term], 0..5).boxed()
    }

    fn without_bases(lines: &[FileLine]) -> Vec<FileLine> {
        lines
            .iter()
            .map(|l| match l {
                FileLine::Text(_) => l.clone(),
                FileLine::Conflict(c) => FileLine::Conflict(Box::new(ConflictTerm {
                    base: None,
                    left: without_bases(&c.left),
                    right: without_bases(&c.right),
                })),
            })
            .collect()
    }

    proptest! {
        /// V1/V2: any text at all is conflict-free in every form.
        #[test]
        fn no_text_is_ever_a_conflict(ls in prop::collection::vec(line(), 1..8)) {
            let text = ls.join("\n");
            let f = FileTerm::from_text(&text);
            prop_assert!(!f.is_conflicted());
            prop_assert_eq!(f.render(), text.clone());
            prop_assert_eq!(FileTerm::from_exchange(&f.to_exchange()).unwrap(), f.clone());
            prop_assert_eq!(f.reread(&text).unwrap(), f);
        }

        /// V3: storage loses nothing, at any nesting depth.
        #[test]
        fn storage_round_trips(ls in lines(2)) {
            let f = FileTerm::from_lines(ls);
            match FileTerm::from_storage(&f.to_storage()) {
                Ok(back) => prop_assert_eq!(back, f),
                Err(_) => prop_assert!(!f.is_conflicted()),
            }
        }

        /// V3: the exchange form keeps everything but the bases.
        #[test]
        fn exchange_round_trips(ls in lines(2)) {
            prop_assume!(!ls.is_empty());
            let f = FileTerm::from_lines(ls);
            let back = FileTerm::from_exchange(&f.to_exchange()).unwrap();
            prop_assert_eq!(back.lines(), without_bases(f.lines()));
        }

        /// V4: tokens keep every value whole.
        #[test]
        fn tokens_round_trip(ls in lines(2)) {
            prop_assume!(!ls.is_empty());
            let f = FileTerm::from_lines(ls);
            let mut table = Vec::new();
            let text = f.to_tokens(&mut table);
            let back = FileTerm::from_tokens(&text, &table).unwrap();
            prop_assert_eq!(back.lines().len(), f.lines().len());
            for (a, b) in back.conflicts().zip(f.conflicts()) {
                prop_assert!(a.same_sides(b));
            }
        }

        /// V5: reading the same edited text again gives the same file.
        #[test]
        fn rereading_twice_changes_nothing(ls in lines(2), at in any::<prop::sample::Index>()) {
            let f = FileTerm::from_lines(ls);
            let text = f.render();
            let mut kept: Vec<&str> = text.split('\n').collect();
            kept.remove(at.index(kept.len()));
            let edited = kept.join("\n");
            if let Ok(once) = f.reread(&edited) {
                prop_assert_eq!(once.render(), edited.clone());
                prop_assert_eq!(once.reread(&edited).unwrap(), once.clone());
                if once.is_conflicted() {
                    prop_assert_eq!(FileTerm::from_storage(&once.to_storage()).unwrap(), once);
                }
            }
        }

        /// V5: an edit outside a conflict never disturbs it.
        #[test]
        fn reread_survives_edits_elsewhere(ls in lines(2)) {
            let f = FileTerm::from_lines(ls);
            prop_assume!(f.is_conflicted());
            let back = f.reread(&format!("new first line\n{}", f.render())).unwrap();
            prop_assert_eq!(&back.lines()[1..], f.lines());
        }
    }
}
