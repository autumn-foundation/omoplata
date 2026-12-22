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
//! The rules are modelled and proved in `verus/omoplata_reland_model.rs`
//! (E1-E5); the tests below check the shipping code against the same
//! properties.

use std::collections::BTreeMap;

use omoplata_identity::{ChangeId, CommitId};

use crate::landed_ref::find_landing;

/// The base a change is merged from, as [`change_base`] chooses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeBase<'a> {
    /// The change already landed on the queue at this tip, so the head already
    /// holds that content: diff from it.
    PriorLanding(&'a CommitId),
    /// The change has not landed on the queue: diff from the queue's merged
    /// trunk as of the change's first snapshot (its authoring time).
    Authored,
}

/// Choose `change`'s merge base for a fold onto `queue`, given the live `refs`.
///
/// Its landing on `queue` (via [`find_landing`], so a pre-ADR-0022 trunk ref
/// counts) wins over the authoring trunk. Only the *target* queue's landing
/// counts: a backport's first trip into another queue is a cherry-pick from the
/// source queue, which the caller handles as [`ChangeBase::Authored`].
/// `is_registered` names the registered queues.
#[must_use]
pub fn change_base<'a>(
    refs: &'a BTreeMap<String, CommitId>,
    queue: &str,
    change: &ChangeId,
    is_registered: impl Fn(&str) -> bool,
) -> ChangeBase<'a> {
    find_landing(refs, queue, change, is_registered).map_or(ChangeBase::Authored, |(_, tip)| {
        ChangeBase::PriorLanding(tip)
    })
}

/// What the trivial three-way step decided for one file ([`trivial_merge`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrivialMerge {
    /// The result is the change's version, byte for byte.
    TakeChange,
    /// The change did not touch the file relative to its base: keep the head.
    KeepHead,
}

/// The three-way merge of one file when at most one side changed, or `None`
/// when both sides changed differently and a merge driver must decide.
///
/// If `head` equals `base`, or both sides agree, the result is the change's
/// version byte for byte (so a resolution landing onto the head it resolved is
/// not re-rendered); if `change` equals `base`, the change did not touch the
/// file and the head is kept. This is the step that makes a re-land of
/// unchanged content a no-op (model E1) and a re-land of an edit exactly that
/// edit (model E2), given a [`ChangeBase::PriorLanding`] base.
#[must_use]
pub fn trivial_merge<T: PartialEq + ?Sized>(
    base: &T,
    head: &T,
    change: &T,
) -> Option<TrivialMerge> {
    if head == base || head == change {
        Some(TrivialMerge::TakeChange)
    } else if change == base {
        Some(TrivialMerge::KeepHead)
    } else {
        None
    }
}

/// The merged text [`trivial_merge`] decides on, or `None` for a driver merge.
#[must_use]
pub fn trivial_three_way<'a>(base: &str, head: &'a str, change: &'a str) -> Option<&'a str> {
    trivial_merge(base, head, change).map(|t| match t {
        TrivialMerge::TakeChange => change,
        TrivialMerge::KeepHead => head,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn reg<'a>(names: &'a [&'a str]) -> impl Fn(&str) -> bool + 'a {
        move |q| names.contains(&q)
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
        let (authored, landed, head, edited) = ("", "v1", "v1", "v2");
        assert_eq!(trivial_three_way(authored, head, edited), None);
        // From its landed tip, the edit applies as is.
        assert_eq!(trivial_three_way(landed, head, edited), Some("v2"));
    }

    proptest! {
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
