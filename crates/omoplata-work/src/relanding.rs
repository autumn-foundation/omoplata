//! Where a change's three-way merge base comes from when it is folded onto a
//! queue's merged trunk (ADR-0023).
//!
//! Reconciliation merges each landing change as `merge(base, left = head,
//! right = change)`. `base` must be the content the change's tree was last in
//! sync with, so that `base → change` is the author's edit and `base → head` is
//! everyone else's.
//!
//! A change that has never landed on the queue was authored against the
//! queue's merged trunk as of its first snapshot ([`ChangeBase::Authored`]).
//! A change that **has** already landed on the queue is different: its earlier
//! content is now part of the head, so its own landed tip is what any later
//! edit starts from ([`ChangeBase::PriorLanding`]). Using the authoring trunk
//! there made the old content look like a second, concurrent add next to the
//! new content — a false conflict on every re-land, and nested conflict markers
//! when an unchanged change was landed again.
//!
//! A file the base has and the change lacks is deleted only if the change held
//! it ([`deleted_paths`], ADR-0034): a workspace can start empty, and then the
//! files it never had are not its business.
//!
//! The rules are modelled and proved in `verus/omoplata_reland_model.rs`
//! (E1-E5) and `verus/omoplata_deletion_model.rs` (F1-F6); the tests below check
//! the shipping code against the same properties.

use std::collections::BTreeMap;

use omoplata_identity::{ChangeId, CommitId};

use crate::landed_ref::find_landing;
use crate::oplog::OpLog;

/// The base a change is merged from, as [`change_origin`] chooses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeBase<'a> {
    /// The change already landed on the queue at this tip, so the head already
    /// holds that content: diff from it.
    PriorLanding(&'a CommitId),
    /// The change has not landed on the queue: diff from the queue's merged
    /// trunk as of the change's first snapshot (its authoring time).
    Authored,
}

/// What a change is diffed from, and what it is known to have held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeOrigin<'a> {
    /// The three-way merge base.
    pub base: ChangeBase<'a>,
    /// A tree the change's working copy had. A base file that is in it and not
    /// in the change was deleted; `None` means no deletion can be told.
    pub held: Option<CommitId>,
}

/// The tree that `change` was started from, if it is another change's work
/// (`omo workspace add --from`), landed or not.
///
/// The log says what the working copy first held, not where that came from. It
/// is another change's if that change had the same tree before.
#[must_use]
pub fn copied_from(log: &OpLog, change: &ChangeId) -> Option<CommitId> {
    let (started, start) = log.start_of(change.as_str())?;
    let held = start.held?;
    let is_copy = log.graph().changes().any(|(other, node)| {
        let mut before = node.revisions.iter().filter(|r| r.seq < started);
        other != change && before.any(|r| r.tree == held)
    });
    is_copy.then_some(held)
}

/// Choose `change`'s merge base for a fold onto `queue`, given the live `refs`
/// of `log`, and find what it held.
///
/// Its landing on `queue` (via [`find_landing`], so a pre-ADR-0022 trunk ref
/// counts) wins over the authoring trunk. Only the *target* queue's landing
/// counts: a backport's first trip into another queue is a cherry-pick from the
/// source queue, which the caller handles as [`ChangeBase::Authored`].
/// `is_registered` names the registered queues.
///
/// A landing is passed over if the change was restarted from a new checkout
/// since: the working copy that landed is not the one that changes are now
/// made in.
#[must_use]
pub fn change_origin<'a>(
    log: &OpLog,
    refs: &'a BTreeMap<String, CommitId>,
    queue: &str,
    change: &ChangeId,
    is_registered: impl Fn(&str) -> bool,
) -> ChangeOrigin<'a> {
    let start = log
        .start_of(change.as_str())
        .map(|(_, start)| start)
        .unwrap_or_default();
    match find_landing(refs, queue, change, is_registered) {
        // This working copy landed it, so it held all of it.
        Some((name, tip)) if start.has_landed(name, tip) => ChangeOrigin {
            base: ChangeBase::PriorLanding(tip),
            held: start.held.map(|_| tip.clone()),
        },
        Some((name, tip)) if start.builds_on(name, tip) => ChangeOrigin {
            base: ChangeBase::PriorLanding(tip),
            held: start.held,
        },
        _ => ChangeOrigin {
            base: ChangeBase::Authored,
            held: start.held,
        },
    }
}

/// The paths a change deletes: those its `base` has, its own tree `change`
/// lacks, and its working copy `held`.
pub fn deleted_paths<'a, T, U>(
    base: &'a BTreeMap<String, T>,
    change: &'a BTreeMap<String, U>,
    held: impl Fn(&str) -> bool + 'a,
) -> impl Iterator<Item = &'a String> {
    base.keys()
        .filter(move |path| !change.contains_key(*path) && held(path))
}

/// The three-way merge of one file when at most one side changed it, or `None`
/// when both sides changed it differently and it must really be merged. A side
/// without the file is `None`, so `Some(None)` says the result has no such file.
///
/// The result is always one side unchanged, so a resolution landing onto the
/// head it resolved is not re-rendered. This is the step that makes a re-land of
/// unchanged content a no-op (model E1) and a re-land of an edit exactly that
/// edit (model E2), given a [`ChangeBase::PriorLanding`] base; it is also
/// `merge3` of `verus/omoplata_git_bridge_model.rs` (T1-T3), path by path.
#[must_use]
pub fn trivial_merge<'a, T: PartialEq + ?Sized>(
    base: Option<&'a T>,
    head: Option<&'a T>,
    change: Option<&'a T>,
) -> Option<Option<&'a T>> {
    if head == change || change == base {
        Some(head)
    } else if head == base {
        Some(change)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oplog::OpKind;
    use proptest::prelude::*;

    fn reg<'a>(names: &'a [&'a str]) -> impl Fn(&str) -> bool + 'a {
        move |q| names.contains(&q)
    }

    fn change_base<'a>(
        refs: &'a BTreeMap<String, CommitId>,
        queue: &str,
        change: &ChangeId,
        is_registered: impl Fn(&str) -> bool,
    ) -> ChangeBase<'a> {
        change_origin(&OpLog::new(), refs, queue, change, is_registered).base
    }

    fn trivial_three_way<'a>(base: &'a str, head: &'a str, change: &'a str) -> Option<&'a str> {
        trivial_merge(Some(base), Some(head), Some(change)).flatten()
    }

    fn refs(pairs: &[(&str, &str)]) -> BTreeMap<String, CommitId> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), CommitId::new(*v)))
            .collect()
    }

    #[test]
    fn never_landed_change_uses_its_authoring_base() {
        let r = refs(&[("ws/a", "t1")]);
        assert_eq!(
            change_base(&r, "trunk", &ChangeId::new("ws/a"), reg(&[])),
            ChangeBase::Authored
        );
    }

    #[test]
    fn landed_change_diffs_from_its_landed_tip() {
        let r = refs(&[("ws/a", "t2"), ("public/trunk/ws/a", "t1")]);
        assert_eq!(
            change_base(&r, "trunk", &ChangeId::new("ws/a"), reg(&[])),
            ChangeBase::PriorLanding(&CommitId::new("t1"))
        );
    }

    #[test]
    fn legacy_trunk_landing_counts() {
        let r = refs(&[("public/ws/a", "t0")]);
        assert_eq!(
            change_base(&r, "trunk", &ChangeId::new("ws/a"), reg(&[])),
            ChangeBase::PriorLanding(&CommitId::new("t0"))
        );
    }

    #[test]
    fn only_the_target_queues_landing_counts() {
        // A first backport into `rel` is a cherry-pick from trunk, not a re-land.
        let r = refs(&[("public/trunk/ws/a", "t1")]);
        assert_eq!(
            change_base(&r, "rel", &ChangeId::new("ws/a"), reg(&["rel"])),
            ChangeBase::Authored
        );
        let r = refs(&[("public/trunk/ws/a", "t1"), ("public/rel/ws/a", "t0")]);
        assert_eq!(
            change_base(&r, "rel", &ChangeId::new("ws/a"), reg(&["rel"])),
            ChangeBase::PriorLanding(&CommitId::new("t0"))
        );
    }

    #[test]
    fn trivial_cases() {
        assert_eq!(trivial_three_way("b", "b", "r"), Some("r"));
        assert_eq!(trivial_three_way("b", "l", "b"), Some("l"));
        assert_eq!(trivial_three_way("b", "x", "x"), Some("x"));
        assert_eq!(trivial_three_way("b", "l", "r"), None);
    }

    #[test]
    fn regression_authoring_base_makes_a_reland_conflict() {
        // The bug: a change landed `v1` onto an empty trunk, then edited to
        // `v2`. From the authoring base (empty) both sides "added" the file.
        let (landed, head, edited) = ("v1", "v1", "v2");
        assert_eq!(trivial_merge(None, Some(head), Some(edited)), None);
        // From its landed tip, the edit applies as is.
        assert_eq!(trivial_three_way(landed, head, edited), Some("v2"));
    }

    fn id(s: &str) -> CommitId {
        CommitId::new(s)
    }

    fn snap(log: &mut OpLog, tree: &str) {
        let parent = log.refs_now().get("ws/a").cloned();
        log.append(
            OpKind::Commit {
                workspace: "a".into(),
                change: ChangeId::new("ws/a"),
                tree: id(tree),
                parent,
                message: None,
            },
            None,
        );
    }

    fn checkout(log: &mut OpLog, tree: &str) {
        let from = log.refs_now().get("ws/a").cloned();
        log.append(
            OpKind::Switch {
                workspace: "a".into(),
                change: ChangeId::new("ws/a"),
                from,
                to: id(tree),
                resumed: false,
            },
            None,
        );
    }

    /// The workspace is registered again in a directory that has `tree`.
    fn resume(log: &mut OpLog, tree: &str) {
        let from = log.refs_now().get("ws/a").cloned();
        log.append(
            OpKind::Switch {
                workspace: "a".into(),
                change: ChangeId::new("ws/a"),
                from,
                to: id(tree),
                resumed: true,
            },
            None,
        );
    }

    fn land(log: &mut OpLog, tree: &str) {
        log.set_ref("public/trunk/ws/a", Some(id(tree)), None);
    }

    /// `(landed base, held)` of `ws/a` on trunk, which must not change when the
    /// whole log is expired.
    fn origin(log: &OpLog) -> (Option<String>, Option<String>) {
        let of = |log: &OpLog| {
            let refs = log.refs_now();
            let origin = change_origin(log, &refs, "trunk", &ChangeId::new("ws/a"), reg(&[]));
            let base = match origin.base {
                ChangeBase::PriorLanding(tip) => Some(tip.to_string()),
                ChangeBase::Authored => None,
            };
            (base, origin.held.map(|h| h.to_string()))
        };
        let mut expired = log.clone();
        expired.expire(u64::MAX, u64::MAX);
        assert_eq!(of(log), of(&expired));
        of(log)
    }

    fn pair(base: Option<&str>, held: Option<&str>) -> (Option<String>, Option<String>) {
        (base.map(str::to_owned), held.map(str::to_owned))
    }

    #[test]
    fn a_change_held_what_it_started_from_until_it_lands() {
        let mut log = OpLog::new();
        assert_eq!(origin(&log), pair(None, None));
        snap(&mut log, "s0");
        snap(&mut log, "s1");
        assert_eq!(origin(&log), pair(None, Some("s0")));
        land(&mut log, "s1");
        snap(&mut log, "s2");
        assert_eq!(origin(&log), pair(Some("s1"), Some("s1")));
    }

    #[test]
    fn a_restart_forgets_the_landing_before_it() {
        let mut log = OpLog::new();
        snap(&mut log, "s0");
        land(&mut log, "s0");
        checkout(&mut log, "t1");
        assert_eq!(origin(&log), pair(None, Some("t1")));
        snap(&mut log, "s1");
        assert_eq!(origin(&log), pair(None, Some("t1")));
        land(&mut log, "s1");
        assert_eq!(origin(&log), pair(Some("s1"), Some("s1")));
    }

    #[test]
    fn landing_the_same_tree_again_after_a_restart_counts() {
        let mut log = OpLog::new();
        snap(&mut log, "s0");
        land(&mut log, "s0");
        checkout(&mut log, "empty");
        snap(&mut log, "s0");
        land(&mut log, "s0");
        assert_eq!(origin(&log), pair(Some("s0"), Some("s0")));
        // Undoing it leaves the first landing's ref, which is the same tree.
        log.undo().unwrap();
        assert_eq!(origin(&log), pair(Some("s0"), Some("s0")));
    }

    #[test]
    fn undoing_a_landing_after_a_restart_does_not_revive_the_old_one() {
        let mut log = OpLog::new();
        snap(&mut log, "full");
        land(&mut log, "full");
        checkout(&mut log, "empty");
        snap(&mut log, "sparse");
        land(&mut log, "sparse");
        log.undo().unwrap();
        assert_eq!(origin(&log), pair(None, Some("empty")));
    }

    #[test]
    fn undoing_a_landing_goes_back_to_the_one_before_it() {
        let mut log = OpLog::new();
        snap(&mut log, "start");
        snap(&mut log, "with mine");
        land(&mut log, "with mine");
        snap(&mut log, "without mine");
        land(&mut log, "without mine");
        log.undo().unwrap();
        // `mine` is landed again, and this working copy did have it.
        assert_eq!(origin(&log), pair(Some("with mine"), Some("with mine")));
    }

    /// Found by the model (F5): content pushed after the last landing, then
    /// worked on here, never held what that landing had.
    #[test]
    fn resuming_keeps_the_base_but_not_what_was_held() {
        let mut log = OpLog::new();
        snap(&mut log, "s0");
        resume(&mut log, "d0");
        assert_eq!(origin(&log), pair(None, Some("d0")));
        checkout(&mut log, "t1");
        snap(&mut log, "s1");
        land(&mut log, "s1");
        resume(&mut log, "d1");
        snap(&mut log, "s2");
        assert_eq!(origin(&log), pair(Some("s1"), Some("d1")));
        land(&mut log, "s2");
        assert_eq!(origin(&log), pair(Some("s2"), Some("s2")));
        checkout(&mut log, "t2");
        assert_eq!(origin(&log), pair(None, Some("t2")));
    }

    #[test]
    fn a_push_onto_a_restarted_change_keeps_its_landing_as_the_base() {
        let mut log = OpLog::new();
        checkout(&mut log, "t0");
        land(&mut log, "s0");
        log.set_ref("ws/a", Some(id("p1")), None);
        assert_eq!(origin(&log), pair(Some("s0"), None));
        land(&mut log, "p1");
        assert_eq!(origin(&log), pair(Some("p1"), None));
    }

    #[test]
    fn work_on_pushed_content_did_not_hold_the_landing_before_it() {
        let mut log = OpLog::new();
        snap(&mut log, "full");
        land(&mut log, "full");
        log.set_ref("ws/a", Some(id("sparse")), None);
        snap(&mut log, "sparse2");
        assert_eq!(origin(&log), pair(Some("full"), Some("sparse2")));
    }

    #[test]
    fn content_set_from_outside_holds_nothing_until_it_is_worked_on() {
        let mut log = OpLog::new();
        snap(&mut log, "s0");
        land(&mut log, "s0");
        log.set_ref("ws/a", Some(id("pushed")), None);
        assert_eq!(origin(&log), pair(Some("s0"), None));
        land(&mut log, "pushed");
        assert_eq!(origin(&log), pair(Some("pushed"), None));
        // The workspace that snapshots next need not have checked it out.
        snap(&mut log, "s1");
        assert_eq!(origin(&log), pair(Some("pushed"), Some("s1")));
    }

    proptest! {
        // F1/F2: a deleted path was in the base and held, and is gone; a path
        // that was never held is not deleted.
        #[test]
        fn deleted_paths_are_exactly_the_held_missing_ones(
            base in proptest::collection::btree_map("[a-e]", 0..2u8, 0..5),
            change in proptest::collection::btree_map("[a-e]", 0..2u8, 0..5),
            held in proptest::collection::btree_set("[a-e]", 0..5),
        ) {
            let got: Vec<_> = deleted_paths(&base, &change, |p| held.contains(p)).cloned().collect();
            for path in ["a", "b", "c", "d", "e"].map(str::to_owned) {
                prop_assert_eq!(
                    got.contains(&path),
                    base.contains_key(&path) && held.contains(&path) && !change.contains_key(&path)
                );
            }
        }

        // E1: re-landing unchanged content keeps the head, whatever it holds.
        #[test]
        fn e1_unchanged_reland_is_a_no_op(landed in ".{0,8}", head in ".{0,8}") {
            prop_assert_eq!(trivial_three_way(&landed, &head, &landed), Some(head.as_str()));
        }

        // E2: when nobody else touched the file since the landing, the edit
        // lands exactly.
        #[test]
        fn e2_reland_applies_the_edit(landed in ".{0,8}", edited in ".{0,8}") {
            prop_assert_eq!(trivial_three_way(&landed, &landed, &edited), Some(edited.as_str()));
        }

        // E3: the trivial step never invents content: its result is one side.
        #[test]
        fn e3_result_is_a_side(b in ".{0,4}", l in ".{0,4}", r in ".{0,4}") {
            if let Some(out) = trivial_three_way(&b, &l, &r) {
                prop_assert!(out == l || out == r);
            }
        }
    }
}
