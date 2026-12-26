//! Stacks: a workspace's linear chain of changes, and the pure half of the
//! verbs that rewrite one (§5.9, ADR-0035).
//!
//! A change in a stack is an edit from its `base` tree to its `tip` tree. The
//! stack is *in step* when each change's base is the tip of the change below.
//! Editing a lower change puts the ones above out of step, and [`sync`] brings
//! them back by replaying each edit onto the new tip below it.
//!
//! An edit that was replayed keeps the version its author wrote
//! ([`StackEntry::source`]), and every later replay starts from that. So the
//! result depends only on where the change sits now, not on the route it took:
//! undoing a lower edit by hand, or swapping two independent changes twice, gives back the exact
//! original instead of a merge of merges.
//!
//! [`reorder`], [`fold`], [`split`] and [`insert`] never change the tree at the
//! top of what they touch. The rules are proved in
//! `verus/omoplata_stack_model.rs` (J1-J10). Merging trees needs the merge
//! drivers, so the caller passes the merge in.

use omoplata_identity::{ChangeId, CommitId};
use serde::{Deserialize, Serialize};

/// An edit: the tree it was made on and the tree it made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// The tree the edit starts from.
    pub base: CommitId,
    /// The tree the edit produces.
    pub tip: CommitId,
}

/// One change of a stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackEntry {
    /// The change.
    pub change: ChangeId,
    /// The tree the change edits: the tip of the change below when that was
    /// last in step. The bottom change has one only if the stack was brought
    /// onto a newer state of its queue ([`rebase_onto`]). Otherwise it is `None`:
    /// that change edits the landing queue's state as of when the stack was
    /// started (ADR-0023).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<CommitId>,
    /// The change's current tree.
    pub tip: CommitId,
    /// The edit as its author made it, if `base -> tip` is a replay of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Version>,
}

/// What a [`crate::OpKind::Restack`] operation did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StackVerb {
    /// Started `change` on top of the workspace's current change.
    New {
        /// The new change.
        change: ChangeId,
    },
    /// Recorded an edit of `change` and replayed the changes above it.
    Amend {
        /// The edited change.
        change: ChangeId,
    },
    /// Moved edits out of `from` into the changes below that they belong to.
    Absorb {
        /// The change the edits were in.
        from: ChangeId,
    },
    /// Swapped two adjacent changes.
    Reorder {
        /// The change that moved down.
        down: ChangeId,
        /// The change that moved up.
        up: ChangeId,
    },
    /// Moved part of `change` into the new change `rest` on top of it.
    Split {
        /// The change that was split, which keeps its name.
        change: ChangeId,
        /// The new change.
        rest: ChangeId,
    },
    /// Merged `change` into the change below it.
    Fold {
        /// The change that is gone.
        change: ChangeId,
        /// The change that now holds both edits.
        into: ChangeId,
    },
    /// Replayed the whole stack onto a newer state of its queue.
    Update {
        /// The tree the bottom change edits now.
        onto: CommitId,
    },
}

impl std::fmt::Display for StackVerb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::New { change } => write!(f, "new {change}"),
            Self::Amend { change } => write!(f, "amend {change}"),
            Self::Absorb { from } => write!(f, "absorb from {from}"),
            Self::Reorder { down, up } => write!(f, "reorder {down} below {up}"),
            Self::Split { change, rest } => write!(f, "split {change} into {change} and {rest}"),
            Self::Fold { change, into } => write!(f, "fold {change} into {into}"),
            Self::Update { onto } => write!(f, "update onto {onto}"),
        }
    }
}

/// Why an edit cannot be replayed: a path that cannot hold a conflict value,
/// such as a binary file changed on both sides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    /// The change that could not be replayed.
    pub change: ChangeId,
    /// The paths in the way, and why.
    pub reason: String,
}

/// The three-way merge a replay needs: `merge(base, onto, tip)` is the edit
/// `base -> tip` applied to `onto`, or the reason it cannot be.
pub trait Merge<E>:
    FnMut(&CommitId, &CommitId, &CommitId) -> Result<Result<CommitId, String>, E>
{
}

impl<E, F> Merge<E> for F where
    F: FnMut(&CommitId, &CommitId, &CommitId) -> Result<Result<CommitId, String>, E>
{
}

/// The edit `entry` stands for. `floor` is the tree a bottom change edits.
fn source_of(entry: &StackEntry, floor: &CommitId) -> Version {
    entry.source.clone().unwrap_or_else(|| Version {
        base: entry.base.clone().unwrap_or_else(|| floor.clone()),
        tip: entry.tip.clone(),
    })
}

/// Replay `source` onto `onto` as `change`.
fn replay<E>(
    change: &ChangeId,
    source: Version,
    onto: &CommitId,
    merge: &mut impl Merge<E>,
) -> Result<Result<StackEntry, Blocked>, E> {
    let (tip, source) = if source.base == *onto {
        (source.tip, None)
    } else {
        match merge(&source.base, onto, &source.tip)? {
            Ok(tip) => (tip, Some(source)),
            Err(reason) => {
                return Ok(Err(Blocked {
                    change: change.clone(),
                    reason,
                }))
            }
        }
    };
    Ok(Ok(StackEntry {
        change: change.clone(),
        base: Some(onto.clone()),
        tip,
        source,
    }))
}

/// Whether each change's base is the tip of the change below it.
#[must_use]
pub fn in_step(entries: &[StackEntry]) -> bool {
    entries
        .windows(2)
        .all(|pair| pair[1].base.as_ref() == Some(&pair[0].tip))
}

/// Replay every change that is out of step with the one below it, bottom up.
///
/// A change that cannot be replayed stops the walk. It and the changes above it
/// keep their bases and tips, which still say what each of them edits, so
/// nothing is lost and a later call can finish.
///
/// # Errors
///
/// Whatever `merge` returns.
pub fn sync<E>(entries: &mut [StackEntry], mut merge: impl Merge<E>) -> Result<Option<Blocked>, E> {
    for i in 1..entries.len() {
        let onto = entries[i - 1].tip.clone();
        // Every change above the bottom has a base, so the floor is not read.
        if entries[i].base.as_ref() == Some(&onto) {
            continue;
        }
        let source = source_of(&entries[i], &onto);
        match replay(&entries[i].change, source, &onto, &mut merge)? {
            Ok(entry) => entries[i] = entry,
            Err(blocked) => return Ok(Some(blocked)),
        }
    }
    Ok(None)
}

/// Replay the whole stack onto `onto`, a newer version of `floor`, the tree the
/// bottom change edits. The bottom change edits `onto` from then on.
///
/// Stops like [`sync`] at a change that cannot be replayed. If that is the
/// bottom one, nothing moved.
///
/// # Errors
///
/// Whatever `merge` returns.
pub fn rebase_onto<E>(
    entries: &mut [StackEntry],
    floor: &CommitId,
    onto: &CommitId,
    mut merge: impl Merge<E>,
) -> Result<Option<Blocked>, E> {
    let Some(bottom) = entries.first_mut() else {
        return Ok(None);
    };
    match replay(&bottom.change, source_of(bottom, floor), onto, &mut merge)? {
        Ok(entry) => *bottom = entry,
        Err(blocked) => return Ok(Some(blocked)),
    }
    sync(entries, merge)
}

/// Put a new, empty change `change` right above entry `at`.
#[must_use]
pub fn insert(entries: &[StackEntry], at: usize, change: ChangeId) -> Vec<StackEntry> {
    let mut out = entries.to_vec();
    if let Some(below) = entries.get(at) {
        out.insert(
            at + 1,
            StackEntry {
                change,
                base: Some(below.tip.clone()),
                tip: below.tip.clone(),
                source: None,
            },
        );
    }
    out
}

/// Swap entries `at` and `at + 1` of a stack that is in step.
///
/// The change moving down is replayed onto what the pair was built on. If the
/// two edits do not commute it carries conflict values there. The change moving
/// up always ends at the tree the pair ended at before, so nothing above the
/// pair changes.
///
/// `floor` is the tree the bottom change edits.
///
/// # Errors
///
/// Whatever `merge` returns.
pub fn reorder<E>(
    entries: &[StackEntry],
    at: usize,
    floor: &CommitId,
    mut merge: impl Merge<E>,
) -> Result<Result<Vec<StackEntry>, Blocked>, E> {
    let mut out = entries.to_vec();
    let (Some(lower), Some(upper)) = (entries.get(at), entries.get(at + 1)) else {
        return Ok(Ok(out));
    };
    let onto = lower.base.clone().unwrap_or_else(|| floor.clone());
    let mut down = match replay(&upper.change, source_of(upper, floor), &onto, &mut merge)? {
        Ok(entry) => entry,
        Err(blocked) => return Ok(Err(blocked)),
    };
    let authored = source_of(lower, floor);
    let up = match replay(&lower.change, authored, &down.tip, &mut merge)? {
        Ok(entry) if entry.tip == upper.tip => entry,
        // The edits do not commute, so what the change does on top of the other
        // one is new: it is whatever leads to the tree the pair ends at.
        _ => StackEntry {
            change: lower.change.clone(),
            base: Some(down.tip.clone()),
            tip: upper.tip.clone(),
            source: None,
        },
    };
    // The bottom of the stack edits whatever it did before.
    down.base.clone_from(&lower.base);
    out[at] = down;
    out[at + 1] = up;
    Ok(Ok(out))
}

/// Merge entry `at` into the entry below it, which keeps its name.
#[must_use]
pub fn fold(entries: &[StackEntry], at: usize) -> Vec<StackEntry> {
    let mut out = entries.to_vec();
    if at > 0 && at < out.len() {
        let gone = out.remove(at);
        out[at - 1].tip = gone.tip;
        out[at - 1].source = None;
    }
    out
}

/// Split entry `at`: it keeps the part of its edit that leads to `part`, and
/// the new change `rest` above it does the remainder.
#[must_use]
pub fn split(entries: &[StackEntry], at: usize, part: CommitId, rest: ChangeId) -> Vec<StackEntry> {
    let mut out = entries.to_vec();
    if let Some(whole) = entries.get(at) {
        out[at].tip = part.clone();
        out[at].source = None;
        out.insert(
            at + 1,
            StackEntry {
                change: rest,
                base: Some(part),
                tip: whole.tip.clone(),
                source: None,
            },
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::convert::Infallible;

    /// A toy tree: one digit per file. Both sides changing a file to different
    /// digits is a conflict, written `!`, except in the last file, which is
    /// "binary" and blocks.
    fn merge(
        base: &CommitId,
        onto: &CommitId,
        tip: &CommitId,
    ) -> Result<Result<CommitId, String>, Infallible> {
        let (b, o, t) = (base.as_str(), onto.as_str(), tip.as_str());
        let last = b.len() - 1;
        let mut out = String::new();
        for (i, ((b, o), t)) in b.chars().zip(o.chars()).zip(t.chars()).enumerate() {
            out.push(if o == t || t == b {
                o
            } else if o == b {
                t
            } else if i == last {
                return Ok(Err("binary".to_owned()));
            } else {
                '!'
            });
        }
        Ok(Ok(CommitId::new(out)))
    }

    fn id(s: &str) -> CommitId {
        CommitId::new(s)
    }

    /// A stack over floor `0000` whose tips are `tips`, named `a`, `b`, ….
    fn stack(tips: &[&str]) -> Vec<StackEntry> {
        let mut below = None;
        tips.iter()
            .zip('a'..)
            .map(|(tip, name)| StackEntry {
                change: ChangeId::new(name),
                base: below.replace(id(tip)),
                tip: id(tip),
                source: None,
            })
            .collect()
    }

    fn floor() -> CommitId {
        id("0000")
    }

    fn tips(entries: &[StackEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.tip.as_str()).collect()
    }

    #[test]
    fn amending_the_bottom_replays_the_rest() {
        let mut s = stack(&["1000", "1100", "1110"]);
        s[0].tip = id("2000");
        assert!(!in_step(&s));
        assert_eq!(sync(&mut s, merge), Ok(None));
        assert!(in_step(&s));
        assert_eq!(tips(&s), ["2000", "2100", "2110"]);
    }

    #[test]
    fn rebasing_onto_a_newer_queue_moves_every_change() {
        let mut s = stack(&["1000", "1100"]);
        assert_eq!(rebase_onto(&mut s, &floor(), &id("0030"), merge), Ok(None));
        assert_eq!(tips(&s), ["1030", "1130"]);
        assert_eq!(s[0].base, Some(id("0030")));
        // A binary file that changed on both sides blocks, and nothing moved.
        let original = stack(&["0001", "1001"]);
        let mut s = original.clone();
        let blocked = rebase_onto(&mut s, &floor(), &id("0002"), merge).unwrap();
        assert_eq!(blocked.unwrap().change, ChangeId::new("a"));
        assert_eq!(s, original);
        assert_eq!(rebase_onto(&mut [], &floor(), &floor(), merge), Ok(None));
    }

    #[test]
    fn a_conflict_is_carried_and_goes_away_with_its_cause() {
        let original = stack(&["1000", "2000", "2100"]);
        let mut s = original.clone();
        s[0].tip = id("3000");
        assert_eq!(sync(&mut s, merge), Ok(None));
        assert_eq!(tips(&s), ["3000", "!000", "!100"]);
        // Taking the edit back restores the others exactly.
        s[0].tip = id("1000");
        assert_eq!(sync(&mut s, merge), Ok(None));
        assert_eq!(s, original);
    }

    #[test]
    fn a_blocked_change_keeps_what_it_edits_and_can_finish_later() {
        let mut s = stack(&["0001", "0002", "0102"]);
        s[0].tip = id("0003");
        let blocked = sync(&mut s, merge).unwrap().unwrap();
        assert_eq!(blocked.change, ChangeId::new("b"));
        assert_eq!(tips(&s), ["0003", "0002", "0102"]);
        assert_eq!(s[1].base, Some(id("0001")));
        // Its author makes it match the new version below.
        s[1].tip = id("0003");
        assert_eq!(sync(&mut s, merge), Ok(None));
        assert_eq!(tips(&s), ["0003", "0003", "0103"]);
    }

    #[test]
    fn reordering_edits_that_do_not_commute_carries_the_conflict_only_below() {
        let s = stack(&["1000", "2000", "2100"]);
        let r = reorder(&s, 0, &floor(), merge).unwrap().unwrap();
        assert_eq!(tips(&r), ["!000", "2000", "2100"]);
        assert_eq!(r[0].change, ChangeId::new("b"));
        assert_eq!(r[0].base, None, "the new bottom edits the queue's state");
        assert!(in_step(&r));
    }

    #[test]
    fn reordering_a_blocked_pair_is_refused() {
        let s = stack(&["0001", "0002"]);
        let blocked = reorder(&s, 0, &floor(), merge).unwrap().unwrap_err();
        assert_eq!(blocked.change, ChangeId::new("b"));
    }

    #[test]
    fn verbs_leave_out_of_range_positions_alone() {
        let s = stack(&["1000", "1100"]);
        assert_eq!(reorder(&s, 1, &floor(), merge), Ok(Ok(s.clone())));
        assert_eq!(fold(&s, 0), s);
        assert_eq!(fold(&s, 2), s);
        assert_eq!(insert(&s, 2, ChangeId::new("x")), s);
        assert_eq!(split(&s, 2, id("0000"), ChangeId::new("x")), s);
    }

    /// Stacks of trees whose "binary" file never changes, so nothing blocks.
    fn stacks() -> impl Strategy<Value = Vec<StackEntry>> {
        proptest::collection::vec("[0-3]{3}0", 2..6)
            .prop_map(|t| stack(&t.iter().map(String::as_str).collect::<Vec<_>>()))
    }

    fn names(entries: &[StackEntry]) -> Vec<String> {
        let mut out: Vec<String> = entries.iter().map(|e| e.change.to_string()).collect();
        out.sort();
        out
    }

    proptest! {
        /// J3-J5: a reorder keeps the stack in step, its changes, and every
        /// tree from the pair's top on; doing it twice when the edits commute
        /// gives back the original.
        #[test]
        fn reorder_properties(s in stacks(), at in 0usize..5) {
            prop_assume!(at + 1 < s.len());
            let r = reorder(&s, at, &floor(), merge).unwrap().unwrap();
            prop_assert!(in_step(&r));
            prop_assert_eq!(names(&r), names(&s));
            prop_assert_eq!(&tips(&r)[at + 1..], &tips(&s)[at + 1..]);
            prop_assert_eq!(&r[at + 2..], &s[at + 2..]);
            if r[at + 1].source.is_some() || r[at].source.is_none() {
                let back = reorder(&r, at, &floor(), merge).unwrap().unwrap();
                prop_assert_eq!(tips(&back), tips(&s));
            }
        }

        /// J3, J5: fold, split and insert keep the stack in step and its top.
        #[test]
        fn fold_split_insert_properties(s in stacks(), at in 0usize..5, part in "[0-3]{3}0") {
            prop_assume!(at < s.len());
            let top = s.last().unwrap().tip.clone();
            let new = ChangeId::new("new");
            for out in [
                fold(&s, at),
                split(&s, at, id(&part), new.clone()),
                insert(&s, at, new),
            ] {
                prop_assert!(in_step(&out));
                prop_assert_eq!(&out.last().unwrap().tip, &top);
            }
            // Folding a split back gives the original change.
            let halves = split(&s, at, id(&part), ChangeId::new("new"));
            let whole = fold(&halves, at + 1);
            prop_assert_eq!(tips(&whole), tips(&s));
        }

        /// J6 for the queue below the stack: going through other states of the
        /// queue on the way to `last` makes no difference.
        #[test]
        fn rebase_onto_does_not_depend_on_the_route(
            s in stacks(),
            detour in proptest::collection::vec("[0-3]{3}0", 0..4),
            last in "[0-3]{3}0",
        ) {
            let mut direct = s.clone();
            rebase_onto(&mut direct, &floor(), &id(&last), merge).unwrap();
            prop_assert!(in_step(&direct));
            prop_assert_eq!(direct[0].base.clone(), Some(id(&last)));
            let mut routed = s;
            let mut below = floor();
            for onto in detour.iter().chain([&last]) {
                rebase_onto(&mut routed, &below, &id(onto), merge).unwrap();
                below = id(onto);
            }
            prop_assert_eq!(routed, direct);
        }

        /// J6: where a change ends up depends on what is below it now, not on
        /// the edits made there on the way.
        #[test]
        fn sync_does_not_depend_on_the_route(
            s in stacks(),
            detour in proptest::collection::vec("[0-3]{3}0", 0..4),
            last in "[0-3]{3}0",
        ) {
            let mut direct = s.clone();
            direct[0].tip = id(&last);
            sync(&mut direct, merge).unwrap();
            let mut routed = s;
            for tip in detour.iter().chain([&last]) {
                routed[0].tip = id(tip);
                sync(&mut routed, merge).unwrap();
            }
            prop_assert_eq!(routed, direct);
        }
    }
}
