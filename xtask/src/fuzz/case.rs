//! A fuzz case: a list of steps, written one per line as plain text.
//!
//! `land agent=1 upto=2 resolve=0` is one step. Every number is a valid argument
//! (the world takes it modulo what exists), and a step that makes no sense where
//! it stands is skipped. So any subset of a case is a case too, which is what
//! lets a failing one be shrunk by deleting lines.

use std::fmt;

use smop::prelude::*;

/// The files a case edits. `dir` and `dir/inner.txt` cannot exist at once.
pub const FILES: [&str; 7] = [
    "notes.txt",
    "src/lib.rs",
    "src/a b.rs",
    "docs/é.md",
    "dir",
    "dir/inner.txt",
    "deep/er/data",
];
/// The number of places in a text file that can be edited independently.
pub const SLOTS: usize = 4;
/// The number of values a slot, file or symlink can get. Few enough that two
/// agents sometimes write the same thing.
pub const VALUES: usize = 24;
/// The number of agents, each with a workspace of its own.
pub const AGENTS: usize = 2;

/// What a step does. See `World::step` for the meaning of each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verb {
    Slot,
    Create,
    Binary,
    Link,
    Exec,
    Newline,
    Delete,
    Ignored,
    Snapshot,
    New,
    Amend,
    Reorder,
    Split,
    Fold,
    Absorb,
    Land,
    Race,
    Undo,
    Refresh,
    Repack,
    Gc,
    Expire,
    Bridge,
    GitEdit,
    Kill,
}

/// A verb's name in a case file, how often it is drawn, and its arguments, each
/// with the number of values drawn for it.
struct Shape {
    verb: Verb,
    name: &'static str,
    weight: u64,
    args: &'static [(&'static str, usize)],
}

const AGENT: (&str, usize) = ("agent", AGENTS);
const FILE: (&str, usize) = ("file", FILES.len());
const AT: (&str, usize) = ("at", SLOTS);
const VALUE: (&str, usize) = ("value", VALUES);

macro_rules! shapes {
    ($($verb:ident $name:literal $weight:literal [$($arg:expr),*];)*) => {
        &[$(Shape { verb: Verb::$verb, name: $name, weight: $weight, args: &[$($arg),*] }),*]
    };
}

static SHAPES: &[Shape] = shapes![
    Slot "slot" 30 [AGENT, FILE, AT, VALUE];
    Create "create" 4 [AGENT, FILE, VALUE];
    Binary "binary" 2 [AGENT, FILE, VALUE];
    Link "link" 2 [AGENT, FILE, VALUE];
    Exec "exec" 3 [AGENT, FILE];
    Newline "newline" 2 [AGENT, FILE];
    Delete "delete" 3 [AGENT, FILE];
    Ignored "ignored" 1 [AGENT, VALUE];
    Snapshot "snapshot" 6 [AGENT];
    New "new" 14 [AGENT];
    Amend "amend" 5 [AGENT, ("down", 3), FILE, AT, VALUE];
    Reorder "reorder" 6 [AGENT, ("index", 3)];
    Split "split" 6 [AGENT, FILE];
    Fold "fold" 2 [AGENT];
    Absorb "absorb" 4 [AGENT, ("all", 2)];
    Land "land" 10 [AGENT, ("upto", 4), ("resolve", 3)];
    Race "race" 3 [];
    Undo "undo" 6 [("back", 6)];
    Refresh "refresh" 2 [AGENT];
    Repack "repack" 2 [("loose", 2)];
    Gc "gc" 2 [];
    Expire "expire" 1 [("keep", 20)];
    Bridge "bridge" 4 [];
    GitEdit "git-edit" 2 [FILE, AT, VALUE];
    Kill "kill" 6 [AGENT, ("command", 4), ("micros", 6000)];
];

fn shape(verb: Verb) -> &'static Shape {
    // Every verb has a row; a unit test holds the table to that.
    SHAPES.iter().find(|s| s.verb == verb).unwrap_or(&SHAPES[0])
}

/// One step: a verb and its arguments, in the order of its `Shape`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub verb: Verb,
    args: Vec<usize>,
}

impl Step {
    /// Argument `i`, reduced to an index below `len`.
    pub fn arg(&self, i: usize, len: usize) -> usize {
        self.args.get(i).copied().unwrap_or(0) % len.max(1)
    }

    /// The verb's name, as in a case file.
    pub fn name(&self) -> &'static str {
        shape(self.verb).name
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())?;
        for ((name, _), value) in shape(self.verb).args.iter().zip(&self.args) {
            write!(f, " {name}={value}")?;
        }
        Ok(())
    }
}

/// Draw a case of `len` steps. The same seed always gives the same case.
pub fn generate(seed: u64, len: usize) -> Vec<Step> {
    let mut rng = Rng(seed);
    let total: u64 = SHAPES.iter().map(|s| s.weight).sum();
    (0..len)
        .map(|_| {
            let mut ticket = rng.below(total);
            let shape = SHAPES
                .iter()
                .find(|s| {
                    let hit = ticket < s.weight;
                    ticket = ticket.saturating_sub(s.weight);
                    hit
                })
                .unwrap_or(&SHAPES[0]);
            let args = shape.args.iter();
            Step {
                verb: shape.verb,
                args: args.map(|&(_, n)| rng.index(n)).collect(),
            }
        })
        .collect()
}

/// Read a case file. Blank lines and lines starting with `#` are ignored.
pub fn parse(text: &str) -> Result<Vec<Step>> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| parse_step(line).with_context(|| format!("bad step {line:?}")))
        .collect()
}

fn parse_step(line: &str) -> Result<Step> {
    let mut words = line.split_whitespace();
    let name = words.next().context("empty")?;
    let shape = SHAPES
        .iter()
        .find(|s| s.name == name)
        .context("unknown verb")?;
    let args = shape
        .args
        .iter()
        .map(|(arg, _)| {
            let word = words.next().with_context(|| format!("{arg} is missing"))?;
            let value = word
                .strip_prefix(arg)
                .and_then(|rest| rest.strip_prefix('='))
                .with_context(|| format!("expected {arg}=<number>, found {word}"))?;
            Ok(value.parse()?)
        })
        .collect::<Result<_>>()?;
    ensure!(words.next().is_none(), "too many arguments");
    Ok(Step {
        verb: shape.verb,
        args,
    })
}

/// Write a case file that [`parse`] reads back.
pub fn render(steps: &[Step]) -> String {
    steps
        .iter()
        .flat_map(|step| [step.to_string(), "\n".into()])
        .collect()
}

/// `SplitMix64`: small, seedable, and stable across releases, so a seed printed
/// by a nightly run still names the same case next year.
struct Rng(u64);

impl Rng {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// An index into something of length `len`.
    fn index(&mut self, len: usize) -> usize {
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        usize::try_from(self.below(len)).unwrap_or(0)
    }

    const fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_case_survives_its_file() {
        let steps = generate(7, 300);
        assert_eq!(parse(&render(&steps)).unwrap(), steps);
        assert_eq!(generate(7, 300), steps);
        assert_ne!(generate(8, 300), steps);
    }

    #[test]
    fn every_verb_is_drawn_under_its_own_name() {
        let steps = generate(1, 5000);
        for row in SHAPES {
            assert!(
                std::ptr::eq(shape(row.verb), row),
                "{} is doubled",
                row.name
            );
            assert!(steps.iter().any(|s| s.verb == row.verb), "{}", row.name);
        }
    }

    #[test]
    fn comments_are_skipped_and_nonsense_is_named() {
        assert_eq!(parse("# seed 1\n\n  gc\n").unwrap().len(), 1);
        for bad in ["frob", "undo", "undo back=x", "undo by=1", "gc keep=1"] {
            let err = parse(bad).unwrap_err();
            assert!(format!("{err:#}").contains(bad), "{err:#}");
        }
    }

    #[test]
    fn arguments_wrap_to_what_exists() {
        let step = parse_step("undo back=5").unwrap();
        assert_eq!(step.arg(0, 3), 2);
        assert_eq!(step.arg(0, 0), 0);
        assert_eq!(step.arg(9, 3), 0);
    }
}
