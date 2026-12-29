//! Cutting a Markdown text into the entries the merge compares.
//!
//! A [`Text`] is a list of top-level blocks. A block starts with the blank lines
//! before it, so the blocks hold every line of the text once, in order. A table
//! is cut further into its head and rows, and a list into its items. What these
//! are is [`pulldown_cmark`]'s decision, so a `#` in a code block is not a heading.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// What a block, or a part of one, is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Heading(HeadingLevel),
    Paragraph,
    Table,
    /// A table's header and delimiter rows, with the number of columns.
    Head(usize),
    Row,
    List {
        ordered: bool,
    },
    Item {
        ordered: bool,
    },
    /// A code block, a quote, HTML, a rule, link definitions.
    Other,
    /// The blank lines at the end of the text. Every text has one, maybe empty.
    Tail,
}

/// How an entry shows its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Style {
    /// A heading's text, or a row's first cell.
    Whole,
    /// Code, bold text or a link that the entry starts with.
    Code,
    Strong,
    Link,
}

/// What an entry says it is about. Names are equal if their texts are: `` `n` ``
/// and `**n**` name one thing.
#[derive(Debug, Clone)]
pub(super) struct Name {
    pub style: Style,
    /// The visible text, in lower case, with single spaces.
    pub text: String,
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for Name {}

impl Hash for Name {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

/// Lower case, with single spaces.
fn normal(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

impl Name {
    fn new(style: Style, text: &str) -> Option<Self> {
        let text = normal(text);
        (!text.is_empty()).then_some(Self { style, text })
    }
}

/// A block, a table row or a list item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub kind: Kind,
    /// Its lines, from the blank lines before it.
    pub lines: Range<usize>,
    /// Where it starts after those blank lines.
    pub body: usize,
    pub name: Option<Name>,
    /// The rows of a table and the items of a list.
    pub parts: Vec<Entry>,
}

/// One version of a Markdown file.
#[derive(Debug)]
pub(super) struct Text<'a> {
    lines: Vec<&'a str>,
    pub blocks: Vec<Entry>,
    /// Where each link label leads, and its title. A label counts in the whole
    /// file, and the first definition of it is the one that is used.
    pub links: HashMap<String, (String, Option<String>)>,
    /// How often each footnote is defined.
    pub footnotes: HashMap<String, usize>,
}

impl<'a> Text<'a> {
    pub fn parse(text: &'a str) -> Self {
        let lines: Vec<&str> = text.split('\n').collect();
        let mut out = Self {
            blocks: Vec::new(),
            links: HashMap::new(),
            footnotes: HashMap::new(),
            lines,
        };
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        let line_at = |byte: usize| starts.partition_point(|s| *s <= byte) - 1;

        let options = Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
        let parser = Parser::new_ext(text, options);
        for (label, link) in parser.reference_definitions().iter() {
            let target = (
                link.dest.to_string(),
                link.title.as_deref().map(str::to_owned),
            );
            out.links.insert(normal(label), target);
        }
        let events: Vec<(Event, Range<usize>)> = parser
            .into_offset_iter()
            .map(|(e, r)| (e, line_at(r.start)..line_at(r.end.max(r.start + 1) - 1) + 1))
            .collect();
        for (event, _) in &events {
            if let Event::Start(Tag::FootnoteDefinition(label)) = event {
                *out.footnotes.entry(normal(label)).or_default() += 1;
            }
        }

        let mut at = 0;
        while at < events.len() {
            let end = closing(&events, at);
            let (event, lines) = &events[at];
            out.push_block(event, lines.clone(), &events[at..end]);
            at = end;
        }
        out.push_uncovered(out.lines.len());
        let from = out.next_line();
        let all = out.lines.len();
        out.blocks.push(Entry {
            kind: Kind::Tail,
            lines: from..all,
            body: all,
            name: None,
            parts: Vec::new(),
        });
        out
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// The exact text of `lines`.
    pub fn text(&self, lines: Range<usize>) -> String {
        let mut out = self.lines[lines.clone()].join("\n");
        if !lines.is_empty() && lines.end < self.lines.len() {
            out.push('\n');
        }
        out
    }

    /// An entry's lines without the blank ones before it.
    pub fn body(&self, entry: &Entry) -> &[&'a str] {
        &self.lines[entry.body..entry.lines.end]
    }

    /// For each line, the kind of block it is in and whether it is that block's
    /// first; `None` for a blank line between blocks.
    pub fn outline(&self) -> Vec<Option<(Kind, bool)>> {
        let mut out = vec![None; self.lines.len()];
        for block in &self.blocks {
            out[block.body..block.lines.end].fill(Some((block.kind, false)));
            if let Some(first) = out.get_mut(block.body) {
                *first = first.map(|(kind, _)| (kind, true));
            }
        }
        out
    }

    fn next_line(&self) -> usize {
        self.blocks.last().map_or(0, |b| b.lines.end)
    }

    fn is_blank(&self, line: usize) -> bool {
        self.lines[line].trim().is_empty()
    }

    /// The end of `lines` without the blank lines at its end.
    fn trimmed(&self, lines: &Range<usize>) -> usize {
        let mut end = lines.end;
        while end > lines.start && self.is_blank(end - 1) {
            end -= 1;
        }
        end
    }

    fn push_block(&mut self, event: &Event, lines: Range<usize>, events: &[(Event, Range<usize>)]) {
        self.push_uncovered(lines.start);
        let from = self.next_line();
        let end = self.trimmed(&lines);
        if lines.start < from || end <= lines.start {
            return;
        }
        let (kind, name) = match event {
            Event::Start(Tag::Heading { level, .. }) => (
                Kind::Heading(*level),
                Name::new(Style::Whole, &visible(events)),
            ),
            Event::Start(Tag::Paragraph) => (Kind::Paragraph, lead_name(events)),
            Event::Start(Tag::Table(_)) => (Kind::Table, None),
            Event::Start(Tag::List(first)) => (
                Kind::List {
                    ordered: first.is_some(),
                },
                None,
            ),
            _ => (Kind::Other, None),
        };
        let mut block = Entry {
            kind,
            lines: from..end,
            body: lines.start,
            name,
            parts: Vec::new(),
        };
        block.parts = match kind {
            Kind::Table => self.rows(&block, events),
            Kind::List { ordered } => self.items(&block, ordered, events),
            _ => Vec::new(),
        };
        self.blocks.push(block);
    }

    /// Lines the parser gives no event for, such as link definitions.
    fn push_uncovered(&mut self, until: usize) {
        let mut line = self.next_line();
        while line < until {
            if self.is_blank(line) {
                line += 1;
                continue;
            }
            let body = line;
            while line < until && !self.is_blank(line) {
                line += 1;
            }
            self.blocks.push(Entry {
                kind: Kind::Other,
                lines: self.next_line()..line,
                body,
                name: None,
                parts: Vec::new(),
            });
        }
    }

    fn rows(&self, table: &Entry, events: &[(Event, Range<usize>)]) -> Vec<Entry> {
        let columns = match &events[0].0 {
            Event::Start(Tag::Table(columns)) => columns.len(),
            _ => 0,
        };
        let mut starts = vec![(table.body, Kind::Head(columns), None)];
        for (i, (event, lines)) in events.iter().enumerate() {
            if matches!(event, Event::Start(Tag::TableRow)) {
                let cell = &events[i + 1..closing(events, i + 1)];
                let name = Name::new(Style::Whole, &visible(cell));
                starts.push((lines.start, Kind::Row, name));
            }
        }
        self.split(table, starts)
    }

    fn items(&self, list: &Entry, ordered: bool, events: &[(Event, Range<usize>)]) -> Vec<Entry> {
        let mut starts = Vec::new();
        let mut at = 1;
        while at < events.len() {
            let end = closing(events, at);
            if matches!(events[at].0, Event::Start(Tag::Item)) {
                let name = lead_name(&events[at + 1..end]);
                starts.push((events[at].1.start, Kind::Item { ordered }, name));
            }
            at = end;
        }
        self.split(list, starts)
    }

    /// Cut a block at the lines where its parts start. Nothing is cut unless the
    /// parts cover the block, each from a line of its own.
    fn split(&self, block: &Entry, starts: Vec<(usize, Kind, Option<Name>)>) -> Vec<Entry> {
        let ordered = starts.windows(2).all(|w| w[0].0 < w[1].0);
        if !ordered || starts.first().map(|s| s.0) != Some(block.body) {
            return Vec::new();
        }
        let ends = starts.iter().skip(1).map(|s| s.0).chain([block.lines.end]);
        let ends: Vec<usize> = ends.collect();
        let mut from = block.lines.start;
        let mut out = Vec::new();
        for ((body, kind, name), end) in starts.into_iter().zip(ends) {
            let end = self.trimmed(&(body..end));
            out.push(Entry {
                kind,
                lines: from..end,
                body,
                name,
                parts: Vec::new(),
            });
            from = end;
        }
        out
    }
}

/// The index after the event that closes the one at `at`.
fn closing(events: &[(Event, Range<usize>)], at: usize) -> usize {
    let mut depth = 0usize;
    for (i, (event, _)) in events.iter().enumerate().skip(at) {
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            return i + 1;
        }
    }
    events.len()
}

/// The text a reader sees.
fn visible(events: &[(Event, Range<usize>)]) -> String {
    let mut out = String::new();
    for (event, _) in events {
        match event {
            Event::Text(t) | Event::Code(t) => out.push_str(t),
            Event::SoftBreak | Event::HardBreak => out.push(' '),
            _ => {}
        }
    }
    out
}

/// The code, bold text or link that a paragraph or item starts with.
fn lead_name(events: &[(Event, Range<usize>)]) -> Option<Name> {
    let at = events.iter().position(|(e, _)| {
        !matches!(
            e,
            Event::Start(Tag::Paragraph) | Event::TaskListMarker(_) | Event::End(TagEnd::Item)
        )
    })?;
    let style = match &events[at].0 {
        Event::Code(_) => Style::Code,
        Event::Start(Tag::Strong) => Style::Strong,
        Event::Start(Tag::Link { .. }) => Style::Link,
        _ => return None,
    };
    Name::new(style, &visible(&events[at..closing(events, at)]))
}
