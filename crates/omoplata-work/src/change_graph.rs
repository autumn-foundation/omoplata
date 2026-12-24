//! The **saved change graph** (§5.3, ADR-0035): every change's parent and
//! revisions, read back from the operation log.
//!
//! The graph has no file of its own. It is a fold of the log's operations, like
//! the refs, so it is in step with them, an undo moves both, and an as-of query
//! ([`crate::OpLog::graph_at`]) works for both. When old operations expire, the
//! checkpoint keeps the graph as of the horizon (ADR-0029).
//!
//! # I6: supersession is well-formed
//!
//! A revision is named by its change and the operation that made it, not by its
//! tree: an author who takes an edit back makes the *same tree* again, and an
//! edge between trees would then be a cycle. Each revision is superseded by the
//! change's next one, and the last revision of a folded change by the revision
//! of the change it went into. Every edge therefore leads to a later operation,
//! which rules out cycles, and to a revision that exists, which rules out
//! orphans. `verus/omoplata_stack_model.rs` proves this for every sequence of
//! operations (J1), and that parents form chains (J2). [`SavedGraph::check`]
//! tests it on a graph read from disk.

use std::collections::{BTreeMap, BTreeSet};

use omoplata_identity::{ChangeId, CommitId};
use serde::{Deserialize, Serialize};

use crate::landed_ref::{parse_landed_ref, PUBLIC_PREFIX};
use crate::oplog::{OpKind, Operation};
use crate::stack::{StackEntry, StackVerb, Version};

/// How a [`Revision`] came to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RevisionKind {
    /// A snapshot of a working copy.
    Snapshot,
    /// A workspace started the change over, or carried on with it, from a
    /// directory or a checkout.
    Checkout,
    /// The change was started on top of another.
    New,
    /// The change below moved, and this one was replayed onto it.
    Rebase,
    /// Edits were absorbed into or out of it.
    Absorb,
    /// It traded places with a neighbor.
    Reorder,
    /// It was split, or split off another.
    Split,
    /// Another change was folded into it.
    Fold,
    /// A carried conflict was resolved into it.
    Resolve,
    /// Its content was set from outside, by a push or `omo ref set`.
    Set,
}

impl RevisionKind {
    /// The word `omo log` prints.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Checkout => "checkout",
            Self::New => "new",
            Self::Rebase => "rebase",
            Self::Absorb => "absorb",
            Self::Reorder => "reorder",
            Self::Split => "split",
            Self::Fold => "fold",
            Self::Resolve => "resolve",
            Self::Set => "set",
        }
    }
}

/// One revision of a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    /// The operation that made it.
    pub seq: u64,
    /// Its tree.
    pub tree: CommitId,
    /// The tree it edits, `None` for the bottom change of a stack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<CommitId>,
    /// How it came to be.
    pub kind: RevisionKind,
}

/// A landing of a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandedAs {
    /// The tree that landed.
    pub tip: CommitId,
    /// The tree it edited then. `None` for a bottom change, or if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<CommitId>,
}

/// The change another one was folded into, and the revision that has both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldedInto {
    /// The change that took the edit.
    pub change: ChangeId,
    /// That change's revision with both edits.
    pub seq: u64,
}

/// A change in the graph.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeNode {
    /// The change this one is stacked on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ChangeId>,
    /// The edit the current revision is a replay of ([`StackEntry::source`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Version>,
    /// Its revisions, oldest first. A checkpoint keeps the newest.
    pub revisions: Vec<Revision>,
    /// Its landings, by landed ref. `public/a/b` can be change `b` on queue `a`
    /// or, from before ADR-0022, change `a/b` on trunk, and only the queue
    /// registry can tell. Both changes have it here; read it with
    /// [`landings`](Self::landings).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub landed: BTreeMap<String, LandedAs>,
    /// Set once the change was folded into another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folded_into: Option<FoldedInto>,
}

impl ChangeNode {
    /// The current revision.
    #[must_use]
    pub fn current(&self) -> Option<&Revision> {
        self.revisions.last()
    }

    /// The tree the current revision edits; `None` for a bottom change.
    #[must_use]
    pub fn base(&self) -> Option<&CommitId> {
        self.current()?.base.as_ref()
    }

    /// The landings that are really of `change`, this node's change, each with its
    /// queue. `is_registered` says whether a queue has a name.
    pub fn landings<'a>(
        &'a self,
        change: &'a ChangeId,
        is_registered: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = (&'a str, &'a LandedAs)> {
        self.landed.iter().filter_map(move |(name, landed)| {
            let parsed = parse_landed_ref(name, &is_registered)?;
            (parsed.change == change.as_str()).then_some((parsed.queue, landed))
        })
    }

    /// Append a revision, unless nothing changed. Seqs only grow (J1).
    fn revise(&mut self, revision: Revision) {
        let fresh = self.current().is_none_or(|last| {
            last.seq < revision.seq && (&last.tree, &last.base) != (&revision.tree, &revision.base)
        });
        if fresh {
            self.revisions.push(revision);
        }
    }

    /// Set the tree of the current revision's edit, keeping what it edits.
    fn retip(&mut self, seq: u64, tree: &CommitId, kind: RevisionKind) {
        self.folded_into = None;
        self.revise(Revision {
            seq,
            tree: tree.clone(),
            base: self.base().cloned(),
            kind,
        });
        self.source = None;
    }
}

/// Every change's parent and revisions. See the [module docs](self).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SavedGraph {
    changes: BTreeMap<ChangeId, ChangeNode>,
}

impl SavedGraph {
    /// Whether no change was ever recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// The change `id`, if it was ever recorded.
    #[must_use]
    pub fn get(&self, id: &ChangeId) -> Option<&ChangeNode> {
        self.changes.get(id)
    }

    /// Every change, in name order.
    pub fn changes(&self) -> impl Iterator<Item = (&ChangeId, &ChangeNode)> {
        self.changes.iter()
    }

    /// The change stacked directly on `id`.
    #[must_use]
    pub fn child(&self, id: &ChangeId) -> Option<&ChangeId> {
        self.changes
            .iter()
            .find(|(_, node)| node.parent.as_ref() == Some(id))
            .map(|(child, _)| child)
    }

    /// The names of the stack `id` is in, bottom first: at least `id` itself.
    #[must_use]
    pub fn stack_names(&self, id: &ChangeId) -> Vec<ChangeId> {
        let above: BTreeMap<&ChangeId, &ChangeId> = self
            .changes
            .iter()
            .filter_map(|(child, node)| Some((node.parent.as_ref()?, child)))
            .collect();
        // J2 says these walks end; the counter only guards a damaged file.
        let limit = self.changes.len();
        let parent = |c: &&ChangeId| self.changes.get(*c).and_then(|n| n.parent.as_ref());
        let below = std::iter::successors(parent(&id), parent).take(limit);
        let mut names: Vec<ChangeId> = below.cloned().collect();
        names.reverse();
        let up = std::iter::successors(Some(id), |c| above.get(*c).copied()).take(limit.max(1));
        names.extend(up.cloned());
        names
    }

    /// The stack `id` is in, bottom first. Empty if `id` has no revision.
    #[must_use]
    pub fn stack_of(&self, id: &ChangeId) -> Vec<StackEntry> {
        self.stack_names(id)
            .into_iter()
            .filter_map(|change| {
                let node = self.changes.get(&change)?;
                let current = node.current()?;
                Some(StackEntry {
                    base: current.base.clone(),
                    tip: current.tree.clone(),
                    source: node.source.clone(),
                    change,
                })
            })
            .collect()
    }

    /// The revision that supersedes the revision of `id` made at `seq`: the
    /// change's next one, or the one it was folded into.
    #[must_use]
    pub fn superseded_by(&self, id: &ChangeId, seq: u64) -> Option<(ChangeId, u64)> {
        let node = self.changes.get(id)?;
        let at = node.revisions.iter().position(|r| r.seq == seq)?;
        match node.revisions.get(at + 1) {
            Some(next) => Some((id.clone(), next.seq)),
            None => node.folded_into.as_ref().map(|f| (f.change.clone(), f.seq)),
        }
    }

    /// Record `op`, which must be in effect (not undone).
    pub(crate) fn apply(&mut self, op: &Operation) {
        let seq = op.seq;
        match &op.kind {
            OpKind::Restack {
                verb,
                before,
                after,
                ..
            } => self.restack(seq, verb, before, after),
            OpKind::Commit { change, tree, .. } => {
                self.node(change).retip(seq, tree, RevisionKind::Snapshot);
            }
            OpKind::Resolve { change, tree, .. } => {
                self.node(change).retip(seq, tree, RevisionKind::Resolve);
            }
            OpKind::Rebase {
                change, new_tip, ..
            } => self.node(change).retip(seq, new_tip, RevisionKind::Rebase),
            OpKind::Switch { change, to, .. } => {
                // The change is a new piece of work now, whatever it was
                // stacked on. The change above still knows what it edits.
                self.detach(change);
                let node = self.node(change);
                node.source = None;
                node.folded_into = None;
                node.revise(Revision {
                    seq,
                    tree: to.clone(),
                    base: None,
                    kind: RevisionKind::Checkout,
                });
            }
            OpKind::SetRef { name, new, .. } => self.set_ref(seq, name, new.as_ref()),
            OpKind::SetPhase { .. } | OpKind::Undo { .. } => {}
        }
    }

    fn node(&mut self, change: &ChangeId) -> &mut ChangeNode {
        self.changes.entry(change.clone()).or_default()
    }

    /// Take `change` out of its stack, which falls into two.
    fn detach(&mut self, change: &ChangeId) {
        for (id, node) in &mut self.changes {
            if id == change || node.parent.as_ref() == Some(change) {
                node.parent = None;
            }
        }
    }

    fn set_ref(&mut self, seq: u64, name: &str, new: Option<&CommitId>) {
        if let Some(landed) = name.strip_prefix(PUBLIC_PREFIX) {
            // `<queue>/<change>`, or the old `<change>` (ADR-0022).
            let of_queue = landed.split_once('/').map(|(_, change)| change);
            for change in of_queue.into_iter().chain([landed]) {
                let Some(node) = self.changes.get_mut(&ChangeId::new(change)) else {
                    continue;
                };
                match new {
                    Some(tip) => {
                        let base = node
                            .current()
                            .filter(|r| r.tree == *tip)
                            .and_then(|r| r.base.clone());
                        let landed = LandedAs {
                            tip: tip.clone(),
                            base,
                        };
                        node.landed.insert(name.to_owned(), landed);
                    }
                    None => {
                        node.landed.remove(name);
                    }
                }
            }
        } else if !["reconciled/", "remotes/"]
            .iter()
            .any(|p| name.starts_with(p))
        {
            let change = ChangeId::new(name);
            match new {
                Some(tip) => self.node(&change).retip(seq, tip, RevisionKind::Set),
                None => self.detach(&change),
            }
        }
    }

    fn restack(&mut self, seq: u64, verb: &StackVerb, before: &[StackEntry], after: &[StackEntry]) {
        for entry in before {
            if let Some(node) = self.changes.get_mut(&entry.change) {
                node.parent = None;
            }
        }
        let mut below = None;
        for entry in after {
            let kind = revision_kind(verb, entry);
            let node = self.node(&entry.change);
            node.parent = below.replace(entry.change.clone());
            node.source.clone_from(&entry.source);
            node.folded_into = None;
            let revision = Revision {
                seq,
                tree: entry.tip.clone(),
                base: entry.base.clone(),
                kind,
            };
            // The change a fold went into gets a revision even if the fold
            // added nothing, so the folded one is never left an orphan (I6).
            match verb {
                StackVerb::Fold { into, .. } if *into == entry.change => {
                    if node.current().is_none_or(|last| last.seq < seq) {
                        node.revisions.push(revision);
                    }
                }
                _ => node.revise(revision),
            }
        }
        if let StackVerb::Fold { change, into } = verb {
            if let Some(node) = self.changes.get_mut(change) {
                node.parent = None;
                node.source = None;
                node.folded_into = Some(FoldedInto {
                    change: into.clone(),
                    seq,
                });
            }
        }
    }

    /// The graph of a checkpoint written before graphs were kept: every change in
    /// `refs`, on its own, with one revision made by operation `seq`.
    pub(crate) fn from_refs(refs: &BTreeMap<String, CommitId>, seq: u64) -> Self {
        let mut graph = Self::default();
        // Changes first: a landing is noted on a change that is there.
        let is_landed = |name: &str| name.starts_with(PUBLIC_PREFIX);
        for landed in [false, true] {
            for (name, tip) in refs.iter().filter(|(name, _)| is_landed(name) == landed) {
                graph.set_ref(seq, name, Some(tip));
            }
        }
        graph
    }

    /// The graph a checkpoint keeps (ADR-0029): the changes that still have a
    /// ref in `refs`, each with only its current revision, so that expired
    /// snapshots can be collected.
    #[must_use]
    pub(crate) fn trimmed(mut self, refs: &BTreeMap<String, CommitId>) -> Self {
        self.changes.retain(|id, _| refs.contains_key(id.as_str()));
        let kept: BTreeSet<ChangeId> = self.changes.keys().cloned().collect();
        for node in self.changes.values_mut() {
            let old = node.revisions.len().saturating_sub(1);
            node.revisions.drain(..old);
            node.folded_into = None;
            node.parent = node.parent.take().filter(|p| kept.contains(p));
            node.landed
                .retain(|name, landed| refs.get(name) == Some(&landed.tip));
        }
        self
    }

    /// Check invariant I6 and that parents form chains.
    ///
    /// # Errors
    ///
    /// Says what is wrong, for a graph read from a damaged file.
    pub fn check(&self) -> Result<(), String> {
        let mut parents = BTreeSet::new();
        for (id, node) in &self.changes {
            if node.revisions.windows(2).any(|w| w[0].seq >= w[1].seq) {
                return Err(format!("the revisions of change {id} are out of order"));
            }
            if let (Some(last), Some(into)) = (node.current(), &node.folded_into) {
                let target = self.changes.get(&into.change);
                let exists = target.is_some_and(|t| t.revisions.iter().any(|r| r.seq == into.seq));
                if !exists || into.seq <= last.seq {
                    return Err(format!(
                        "change {id} was folded into a revision of {} that is not there",
                        into.change
                    ));
                }
            }
            if let Some(parent) = &node.parent {
                if !self.changes.contains_key(parent) {
                    return Err(format!("change {id} is stacked on unknown change {parent}"));
                }
                if !parents.insert(parent) {
                    return Err(format!("two changes are stacked on {parent}"));
                }
                if self.on_a_cycle(id) {
                    return Err(format!("change {id} is stacked on itself"));
                }
            }
        }
        Ok(())
    }

    fn on_a_cycle(&self, id: &ChangeId) -> bool {
        let parent = |c: &&ChangeId| self.changes.get(*c).and_then(|n| n.parent.as_ref());
        std::iter::successors(parent(&id), parent)
            .take(self.changes.len())
            .any(|p| p == id)
    }
}

fn revision_kind(verb: &StackVerb, entry: &StackEntry) -> RevisionKind {
    let is = |change: &ChangeId| *change == entry.change;
    match verb {
        StackVerb::New { change } if is(change) => RevisionKind::New,
        StackVerb::Amend { change } if is(change) => RevisionKind::Snapshot,
        StackVerb::Absorb { .. } => RevisionKind::Absorb,
        StackVerb::Reorder { down, up } if is(down) || is(up) => RevisionKind::Reorder,
        StackVerb::Split { change, rest } if is(change) || is(rest) => RevisionKind::Split,
        StackVerb::Fold { into, .. } if is(into) => RevisionKind::Fold,
        _ => RevisionKind::Rebase,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack;
    use crate::OpLog;
    use proptest::prelude::*;

    fn id(s: &str) -> CommitId {
        CommitId::new(s)
    }

    fn change(s: &str) -> ChangeId {
        ChangeId::new(s)
    }

    fn commit(log: &mut OpLog, name: &str, tree: &str) {
        let parent = log.refs_now().get(name).cloned();
        log.append(
            OpKind::Commit {
                workspace: "w".into(),
                change: change(name),
                tree: id(tree),
                parent,
                message: None,
            },
            None,
        );
    }

    /// Append the stack step that turns the stack of `of` into `after`.
    fn restack(log: &mut OpLog, of: &str, verb: StackVerb, after: Vec<StackEntry>) {
        let before = log.graph().stack_of(&change(of));
        log.append(
            OpKind::Restack {
                workspace: "w".into(),
                verb,
                from: change(of),
                to: change(of),
                before,
                after,
            },
            None,
        );
    }

    fn new_on(log: &mut OpLog, below: &str, name: &str) {
        let entries = log.graph().stack_of(&change(below));
        let at = entries.iter().position(|e| e.change == change(below));
        let after = stack::insert(&entries, at.unwrap(), change(name));
        restack(
            log,
            below,
            StackVerb::New {
                change: change(name),
            },
            after,
        );
    }

    fn fold_top(log: &mut OpLog, of: &str) {
        let entries = log.graph().stack_of(&change(of));
        let [.., into, gone] = entries.as_slice() else {
            return;
        };
        let verb = StackVerb::Fold {
            change: gone.change.clone(),
            into: into.change.clone(),
        };
        let after = stack::fold(&entries, entries.len() - 1);
        restack(log, of, verb, after);
    }

    fn names(graph: &SavedGraph, of: &str) -> Vec<String> {
        let stack = graph.stack_of(&change(of));
        stack.iter().map(|e| e.change.to_string()).collect()
    }

    fn abc() -> OpLog {
        let mut log = OpLog::new();
        commit(&mut log, "a", "t1");
        new_on(&mut log, "a", "b");
        commit(&mut log, "b", "t2");
        new_on(&mut log, "b", "c");
        commit(&mut log, "c", "t3");
        log
    }

    #[test]
    fn parents_and_revisions_survive_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oplog.jsonl");
        abc().save(&path).unwrap();
        let graph = OpLog::load(&path).unwrap().graph();
        for of in ["a", "b", "c"] {
            assert_eq!(names(&graph, of), ["a", "b", "c"]);
        }
        let b = graph.get(&change("b")).unwrap();
        assert_eq!(b.parent, Some(change("a")));
        let kinds: Vec<_> = b.revisions.iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [RevisionKind::New, RevisionKind::Snapshot]);
        assert_eq!(b.base(), Some(&id("t1")));
        assert_eq!(graph.child(&change("a")), Some(&change("b")));
        graph.check().unwrap();
    }

    #[test]
    fn taking_an_edit_back_is_a_new_revision_not_a_cycle() {
        let mut log = OpLog::new();
        for tree in ["t1", "t2", "t1"] {
            commit(&mut log, "a", tree);
        }
        let graph = log.graph();
        graph.check().unwrap();
        assert_eq!(graph.superseded_by(&change("a"), 0), Some((change("a"), 1)));
        assert_eq!(graph.superseded_by(&change("a"), 1), Some((change("a"), 2)));
        assert_eq!(graph.superseded_by(&change("a"), 2), None);
    }

    #[test]
    fn a_folded_change_is_superseded_even_if_it_was_empty() {
        let mut log = abc();
        new_on(&mut log, "c", "empty");
        fold_top(&mut log, "a");
        let graph = log.graph();
        graph.check().unwrap();
        assert_eq!(names(&graph, "a"), ["a", "b", "c"]);
        let empty = graph.get(&change("empty")).unwrap();
        let last = empty.current().unwrap().seq;
        assert_eq!(
            graph.superseded_by(&change("empty"), last),
            Some((change("c"), last + 1))
        );
        assert!(!log.refs_now().contains_key("empty"));
        log.undo().unwrap();
        assert_eq!(names(&log.graph(), "a"), ["a", "b", "c", "empty"]);
        assert!(log.refs_now().contains_key("empty"));
    }

    #[test]
    fn starting_a_change_over_takes_it_out_of_its_stack() {
        let mut log = abc();
        log.append(
            OpKind::Switch {
                workspace: "w".into(),
                change: change("b"),
                from: Some(id("t2")),
                to: id("t9"),
                resumed: false,
            },
            None,
        );
        let graph = log.graph();
        graph.check().unwrap();
        assert_eq!(names(&graph, "a"), ["a"]);
        assert_eq!(names(&graph, "b"), ["b"]);
        assert_eq!(graph.get(&change("b")).unwrap().base(), None);
        let c = graph.stack_of(&change("c"));
        assert_eq!(c[0].base, Some(id("t2")), "c still knows what it edits");
    }

    #[test]
    fn a_landing_remembers_what_the_change_edited_then() {
        let mut log = abc();
        log.set_ref("public/trunk/b", Some(id("t2")), None);
        log.set_ref("public/rel/b", Some(id("other")), None);
        let graph = log.graph();
        let landed = &graph.get(&change("b")).unwrap().landed;
        assert_eq!(landed["public/trunk/b"].base, Some(id("t1")));
        assert_eq!(landed["public/rel/b"].base, None, "not its current tree");
        log.undo().unwrap();
        assert_eq!(log.graph().get(&change("b")).unwrap().landed.len(), 1);
    }

    #[test]
    fn expiry_keeps_stacks_and_lets_old_revisions_go() {
        let mut log = abc();
        log.set_ref("public/trunk/a", Some(id("t1")), None);
        commit(&mut log, "a", "t4");
        let before = log.graph();
        let next = log.next_seq();
        log.expire(next, next);
        assert!(log.operations().is_empty());
        let after = log.graph();
        after.check().unwrap();
        assert_eq!(after.stack_of(&change("b")), before.stack_of(&change("b")));
        assert_eq!(after.get(&change("a")).unwrap().revisions.len(), 1);
        assert_eq!(after.get(&change("a")).unwrap().landed.len(), 1);
        // The bottom's authoring base is every change's, so any may become it.
        for name in ["a", "b", "c"] {
            assert_eq!(log.start_of(name).unwrap().0, 0);
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oplog.jsonl");
        log.save(&path).unwrap();
        assert_eq!(OpLog::load(&path).unwrap().graph(), after);
    }

    #[test]
    fn a_reused_name_starts_where_its_own_stack_did() {
        let mut log = OpLog::new();
        commit(&mut log, "a", "t1");
        new_on(&mut log, "a", "b");
        let first = log.next_seq() - 1;
        log.undo().unwrap();
        log.set_ref("a", None, None);
        commit(&mut log, "z", "t2");
        let second = log.next_seq() - 1;
        new_on(&mut log, "z", "b");
        commit(&mut log, "b", "t3");
        let expired = |log: &OpLog| {
            let mut log = log.clone();
            log.expire(u64::MAX, u64::MAX);
            log.start_of("b").map(|(seq, _)| seq)
        };
        assert_eq!(log.start_of("b").unwrap().0, second);
        assert_eq!(expired(&log), Some(second));

        // Going back to the first `b` brings its start back.
        log.undo_to(first).unwrap();
        assert_eq!(names(&log.graph(), "b"), ["a", "b"]);
        assert_eq!(log.start_of("b").unwrap().0, 0);
        assert_eq!(expired(&log), Some(0));
    }

    #[test]
    fn a_damaged_graph_is_refused() {
        let node = |parent: &str| ChangeNode {
            parent: Some(change(parent)),
            ..ChangeNode::default()
        };
        let graph = |nodes: &[(&str, ChangeNode)]| SavedGraph {
            changes: nodes
                .iter()
                .map(|(n, node)| (change(n), node.clone()))
                .collect(),
        };
        let cycle = graph(&[("a", node("b")), ("b", node("a"))]);
        assert!(cycle.check().unwrap_err().contains("stacked on itself"));
        // Reading it does not hang either.
        assert!(cycle.stack_names(&change("a")).len() <= 4);
        assert!(graph(&[("a", node("x"))]).check().is_err());
        let fork = graph(&[
            ("a", ChangeNode::default()),
            ("b", node("a")),
            ("c", node("a")),
        ]);
        assert!(fork.check().unwrap_err().contains("two changes"));
        let revision = |seq| Revision {
            seq,
            tree: id("t"),
            base: None,
            kind: RevisionKind::Set,
        };
        let unordered = ChangeNode {
            revisions: vec![revision(2), revision(1)],
            ..ChangeNode::default()
        };
        assert!(graph(&[("a", unordered)]).check().is_err());
        let orphan = ChangeNode {
            revisions: vec![revision(1)],
            folded_into: Some(FoldedInto {
                change: change("b"),
                seq: 2,
            }),
            ..ChangeNode::default()
        };
        assert!(graph(&[("a", orphan)]).check().is_err());
    }

    /// One random step on a log.
    fn random_step(log: &mut OpLog, kind: u8, n: u8) {
        let live: Vec<String> = log.refs_now().into_keys().collect();
        let live: Vec<&String> = live.iter().filter(|r| !r.contains('/')).collect();
        let Some(name) = (!live.is_empty()).then(|| live[usize::from(n) % live.len()]) else {
            commit(log, "c0", "t0");
            return;
        };
        let first = log.next_seq();
        match kind {
            0 => commit(log, name, &format!("t{}", n % 4)),
            1 | 2 => new_on(log, name, &format!("c{first}")),
            3 => fold_top(log, name),
            4 => {
                log.append(
                    OpKind::Switch {
                        workspace: "w".into(),
                        change: change(name),
                        from: None,
                        to: id("t5"),
                        resumed: n.is_multiple_of(2),
                    },
                    None,
                );
            }
            5 => {
                log.set_ref(name.clone(), (!n.is_multiple_of(3)).then(|| id("t6")), None);
            }
            6 => {
                let tip = log.refs_now()[name.as_str()].clone();
                log.set_ref(format!("public/trunk/{name}"), Some(tip), None);
                log.set_ref("reconciled/trunk", Some(id("r")), None);
            }
            7 => {
                let _ = log.undo_step();
            }
            _ => {
                let to = u64::from(n) % first;
                let _ = log.undo_to(to);
            }
        }
        log.close_step(first);
    }

    proptest! {
        /// J1, J2: whatever happens, the graph is well-formed, and every ref of
        /// a change is its current revision.
        #[test]
        fn every_history_gives_a_well_formed_graph(
            steps in proptest::collection::vec((0u8..9, any::<u8>()), 0..30),
            horizon in 0u64..40,
        ) {
            let mut log = OpLog::new();
            for (kind, n) in steps {
                random_step(&mut log, kind, n);
                let graph = log.graph();
                prop_assert_eq!(graph.check(), Ok(()));
                for (name, tip) in log.refs_now() {
                    if let Some(node) = graph.get(&change(&name)) {
                        prop_assert_eq!(&node.current().unwrap().tree, &tip);
                    }
                }
            }
            // An expiry changes no stack.
            let (before, refs) = (log.graph(), log.refs_now());
            log.expire(horizon, u64::MAX);
            let after = log.graph();
            prop_assert_eq!(after.check(), Ok(()));
            prop_assert_eq!(&log.refs_now(), &refs);
            for name in refs.keys().filter(|r| !r.contains('/')) {
                prop_assert_eq!(after.stack_of(&change(name)), before.stack_of(&change(name)));
            }
        }

        /// J8: undoing to an operation gives back the refs and the graph of
        /// that time, and one more step redoes everything.
        #[test]
        fn undo_to_restores_that_time(
            steps in proptest::collection::vec((0u8..9, any::<u8>()), 1..20),
            at in any::<u8>(),
        ) {
            let mut log = OpLog::new();
            for (kind, n) in steps {
                random_step(&mut log, kind, n);
            }
            let (refs, graph) = (log.refs_now(), log.graph());
            let seq = u64::from(at) % log.next_seq();
            let first = log.next_seq();
            let undone = log.undo_to(seq).unwrap();
            log.close_step(first);
            prop_assert_eq!(log.refs_now(), log.refs_at(seq).unwrap());
            prop_assert_eq!(log.graph(), log.graph_at(seq).unwrap());
            if !undone.is_empty() {
                log.undo_step().unwrap();
                prop_assert_eq!(log.refs_now(), refs);
                prop_assert_eq!(log.graph(), graph);
            }
        }
    }
}
