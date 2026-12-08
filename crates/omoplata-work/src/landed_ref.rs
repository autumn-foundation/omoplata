//! The landed-ref namespace (ADR-0022): which `public/…` ref a landing writes,
//! and which queue owns a `public/…` ref when it is read back.
//!
//! Every queue, `trunk` included, lands change `c` at `public/<queue>/<c>`
//! ([`queue_ref`]). Before ADR-0022 `trunk` landed at `public/<c>`, so a trunk
//! landing of a change named `release/x` wrote `public/release/x` and was read
//! as a `release` landing (issue #50). Those old-shape refs still load:
//! [`parse_landed_ref`] reads `public/<rest>` as a trunk landing of `<rest>`
//! unless its first segment is `trunk` or a registered queue, and
//! [`migrate_captured_legacy_refs`] moves the old-shape refs in a queue's
//! namespace to `public/trunk/…` before that queue is registered.
//!
//! The rules are modelled and proved in `verus/omoplata_landed_ref_model.rs`
//! (N1-N7); the tests below check the shipping code against the same
//! properties.

use std::collections::BTreeMap;

use omoplata_identity::{ChangeId, CommitId};

use crate::error::WorkError;
use crate::oplog::{OpKind, OpLog};

/// The queue that always exists (ADR-0009).
pub const TRUNK: &str = "trunk";

/// The namespace every landing ref lives under.
pub const PUBLIC_PREFIX: &str = "public/";

/// The op-log note on the ref moves [`migrate_captured_legacy_refs`] records,
/// so readers of history (the git bridge) can tell a move from a landing.
pub const MIGRATION_NOTE: &str = "migrate legacy trunk landing";

/// Which ref shape a landed ref has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefLayout {
    /// `public/<queue>/<change>` (ADR-0022, every queue).
    Current,
    /// `public/<change>`, trunk's shape before ADR-0022.
    Legacy,
}

/// A `public/…` ref read back as a landing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LandedRef<'a> {
    /// The queue the ref belongs to.
    pub queue: &'a str,
    /// The change it lands.
    pub change: &'a str,
    /// Its shape.
    pub layout: RefLayout,
}

/// The ref a landing of `change` on `queue` writes: `public/<queue>/<change>`.
#[must_use]
pub fn queue_ref(queue: &str, change: &ChangeId) -> String {
    format!("{PUBLIC_PREFIX}{queue}/{}", change.as_str())
}

/// The pre-ADR-0022 trunk ref for `change`: `public/<change>`.
#[must_use]
pub fn legacy_trunk_ref(change: &ChangeId) -> String {
    format!("{PUBLIC_PREFIX}{}", change.as_str())
}

/// Whether `name` can name a queue: one non-empty ref segment with no `/` or
/// whitespace, and not `.` or `..`. A `/` would make `public/<queue>/<change>`
/// ambiguous, which is the whole point of the namespace.
#[must_use]
pub fn is_valid_queue_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_whitespace() || c.is_control())
}

/// Check a queue name with [`is_valid_queue_name`].
///
/// # Errors
///
/// [`WorkError::InvalidQueueName`] when the name is not a single ref segment.
pub fn validate_queue_name(name: &str) -> Result<(), WorkError> {
    if is_valid_queue_name(name) {
        Ok(())
    } else {
        Err(WorkError::InvalidQueueName(name.to_owned()))
    }
}

/// Read a ref as a landing, or `None` when it is not under `public/`.
///
/// `public/trunk/<c>` is trunk's change `c`; `public/<q>/<c>` with `q`
/// registered is `q`'s change `c`; any other `public/<rest>` is an old-shape
/// trunk landing of `<rest>` (whose id may contain `/`, e.g. `ws/hotfix`).
pub fn parse_landed_ref<'a>(
    name: &'a str,
    is_registered: impl Fn(&str) -> bool,
) -> Option<LandedRef<'a>> {
    let rest = name.strip_prefix(PUBLIC_PREFIX)?;
    if rest.is_empty() {
        return None;
    }
    if let Some((first, change)) = rest.split_once('/') {
        if !change.is_empty() && (first == TRUNK || is_registered(first)) {
            return Some(LandedRef {
                queue: first,
                change,
                layout: RefLayout::Current,
            });
        }
    }
    Some(LandedRef {
        queue: TRUNK,
        change: rest,
        layout: RefLayout::Legacy,
    })
}

/// One landing on a queue, as [`landed_on`] returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Landing<'a> {
    /// The ref that records it.
    pub ref_name: &'a str,
    /// The landed tip.
    pub tip: &'a CommitId,
    /// The ref's shape.
    pub layout: RefLayout,
}

/// Every change landed on `queue`, keyed by change id. When a change has both
/// a current and an old-shape trunk ref (it was relanded after ADR-0022), the
/// current one wins and the old one is stale.
pub fn landed_on<'a>(
    refs: &'a BTreeMap<String, CommitId>,
    queue: &str,
    is_registered: impl Fn(&str) -> bool,
) -> BTreeMap<&'a str, Landing<'a>> {
    let mut out: BTreeMap<&'a str, Landing<'a>> = BTreeMap::new();
    for (name, tip) in refs {
        let Some(parsed) = parse_landed_ref(name, &is_registered) else {
            continue;
        };
        if parsed.queue != queue {
            continue;
        }
        let landing = Landing {
            ref_name: name,
            tip,
            layout: parsed.layout,
        };
        match out.get(parsed.change) {
            Some(existing) if existing.layout == RefLayout::Current => {}
            _ => {
                out.insert(parsed.change, landing);
            }
        }
    }
    out
}

/// The ref and tip recording `change`'s landing on `queue`, if it has one:
/// the current ref first, then (trunk only) the old shape when it really
/// parses as trunk's `change`.
pub fn find_landing<'a>(
    refs: &'a BTreeMap<String, CommitId>,
    queue: &str,
    change: &ChangeId,
    is_registered: impl Fn(&str) -> bool,
) -> Option<(&'a str, &'a CommitId)> {
    if let Some((name, tip)) = refs.get_key_value(&queue_ref(queue, change)) {
        return Some((name.as_str(), tip));
    }
    if queue != TRUNK {
        return None;
    }
    let legacy = legacy_trunk_ref(change);
    let (name, tip) = refs.get_key_value(&legacy)?;
    let parsed = parse_landed_ref(name, &is_registered)?;
    (parsed.queue == TRUNK
        && parsed.layout == RefLayout::Legacy
        && parsed.change == change.as_str())
    .then_some((name.as_str(), tip))
}

/// The old-shape trunk refs that registering `new_queue` would hand to it:
/// `public/<new_queue>/<rest>` refs that currently read as trunk landings.
pub fn legacy_refs_captured_by<'a>(
    refs: &'a BTreeMap<String, CommitId>,
    new_queue: &str,
    is_registered: impl Fn(&str) -> bool,
) -> Vec<&'a str> {
    if new_queue == TRUNK || is_registered(new_queue) {
        return Vec::new();
    }
    refs.keys()
        .filter(|name| {
            parse_landed_ref(name, &is_registered).is_some_and(|p| {
                p.layout == RefLayout::Legacy
                    && p.change
                        .split_once('/')
                        .is_some_and(|(first, rest)| first == new_queue && !rest.is_empty())
            })
        })
        .map(String::as_str)
        .collect()
}

/// Move every old-shape trunk ref in `new_queue`'s namespace to
/// `public/trunk/…`, so registering `new_queue` afterwards changes the owner
/// of no ref (model N6). Returns the `(old, new)` names moved. Call it under
/// the repository lock, before the registry write.
pub fn migrate_captured_legacy_refs(
    op_log: &mut OpLog,
    new_queue: &str,
    is_registered: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    let refs = op_log.refs_now();
    let moves: Vec<(String, String, CommitId)> =
        legacy_refs_captured_by(&refs, new_queue, &is_registered)
            .into_iter()
            .filter_map(|old| {
                let change = old.strip_prefix(PUBLIC_PREFIX)?;
                let new = queue_ref(TRUNK, &ChangeId::new(change));
                Some((old.to_owned(), new, refs.get(old)?.clone()))
            })
            .collect();
    let mut done = Vec::with_capacity(moves.len());
    for (old, new, tip) in moves {
        let note = Some(format!(
            "{MIGRATION_NOTE} {old} -> {new} (queue {new_queue} registered)"
        ));
        let prior = op_log.refs_now().get(&new).cloned();
        // A ref already at the new name is the newer landing; keep it.
        if prior.is_none() {
            op_log.append(
                OpKind::SetRef {
                    name: new.clone(),
                    old: None,
                    new: Some(tip.clone()),
                },
                note.clone(),
            );
        }
        op_log.append(
            OpKind::SetRef {
                name: old.clone(),
                old: Some(tip),
                new: None,
            },
            note,
        );
        done.push((old, new));
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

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
    fn every_queue_lands_under_its_own_segment() {
        let c = ChangeId::new("ws/a");
        assert_eq!(queue_ref("trunk", &c), "public/trunk/ws/a");
        assert_eq!(queue_ref("release-1.2", &c), "public/release-1.2/ws/a");
        assert_eq!(legacy_trunk_ref(&c), "public/ws/a");
    }

    #[test]
    fn issue_50_trunk_landing_of_queue_named_change_stays_trunks() {
        // Regression: `release/evil` landed on trunk used to write
        // `public/release/evil` and count toward `release`.
        let name = queue_ref(TRUNK, &ChangeId::new("release/evil"));
        let parsed = parse_landed_ref(&name, reg(&["release"])).unwrap();
        assert_eq!(parsed.queue, TRUNK);
        assert_eq!(parsed.change, "release/evil");
        let r = refs(&[(&name, "c1")]);
        assert!(landed_on(&r, "release", reg(&["release"])).is_empty());
        assert_eq!(landed_on(&r, TRUNK, reg(&["release"])).len(), 1);
    }

    #[test]
    fn legacy_trunk_refs_still_load() {
        let r = refs(&[("public/ws/a", "c-a"), ("public/git-import", "c-g")]);
        let on_trunk = landed_on(&r, TRUNK, reg(&["release"]));
        assert_eq!(
            on_trunk.keys().copied().collect::<Vec<_>>(),
            ["git-import", "ws/a"]
        );
        assert!(on_trunk.values().all(|l| l.layout == RefLayout::Legacy));
        let found = find_landing(&r, TRUNK, &ChangeId::new("ws/a"), reg(&[])).unwrap();
        assert_eq!(found, ("public/ws/a", &CommitId::new("c-a")));
    }

    #[test]
    fn current_ref_shadows_a_stale_legacy_ref() {
        let r = refs(&[("public/ws/a", "old"), ("public/trunk/ws/a", "new")]);
        let on_trunk = landed_on(&r, TRUNK, reg(&[]));
        assert_eq!(on_trunk.len(), 1);
        assert_eq!(on_trunk["ws/a"].tip, &CommitId::new("new"));
        assert_eq!(
            find_landing(&r, TRUNK, &ChangeId::new("ws/a"), reg(&[]))
                .unwrap()
                .0,
            "public/trunk/ws/a"
        );
    }

    #[test]
    fn landings_iterate_in_change_order_whatever_the_layout() {
        // Overlay order must not depend on which refs were migrated: by ref
        // name `public/trunk/ws/b` sorts before `public/ws/a`.
        let r = refs(&[("public/ws/a", "a"), ("public/trunk/ws/b", "b")]);
        let order: Vec<&str> = landed_on(&r, TRUNK, reg(&[])).into_keys().collect();
        assert_eq!(order, ["ws/a", "ws/b"]);
    }

    #[test]
    fn trunk_lookup_never_returns_a_queue_ref() {
        let r = refs(&[("public/release/x", "c")]);
        assert!(find_landing(&r, TRUNK, &ChangeId::new("release/x"), reg(&["release"])).is_none());
        assert!(find_landing(&r, "release", &ChangeId::new("x"), reg(&["release"])).is_some());
    }

    #[test]
    fn edge_shapes() {
        assert!(parse_landed_ref("ws/a", reg(&[])).is_none());
        assert!(parse_landed_ref("public/", reg(&[])).is_none());
        // A bare queue name or a trailing slash is not a current-layout ref.
        let p = parse_landed_ref("public/release/", reg(&["release"])).unwrap();
        assert_eq!((p.queue, p.layout), (TRUNK, RefLayout::Legacy));
        let p = parse_landed_ref("public/trunk", reg(&[])).unwrap();
        assert_eq!(
            (p.queue, p.change, p.layout),
            (TRUNK, "trunk", RefLayout::Legacy)
        );
    }

    #[test]
    fn queue_names_are_single_segments() {
        for ok in ["trunk", "release", "release-1.2", "strict-q"] {
            assert!(is_valid_queue_name(ok), "{ok}");
        }
        for bad in ["", ".", "..", "release/1", "a b", "a\\b"] {
            assert!(validate_queue_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn registration_migration_moves_only_the_captured_refs() {
        let mut log = OpLog::new();
        log.set_ref("public/release/evil", Some(CommitId::new("e")), None);
        log.set_ref("public/ws/a", Some(CommitId::new("a")), None);
        log.set_ref("public/beta/x", Some(CommitId::new("b")), None);
        let moved = migrate_captured_legacy_refs(&mut log, "release", reg(&["beta"]));
        assert_eq!(
            moved,
            [(
                "public/release/evil".to_owned(),
                "public/trunk/release/evil".to_owned()
            )]
        );
        let now = log.refs_now();
        assert!(!now.contains_key("public/release/evil"));
        assert_eq!(
            now.get("public/trunk/release/evil"),
            Some(&CommitId::new("e"))
        );
        assert!(now.contains_key("public/ws/a") && now.contains_key("public/beta/x"));
        // After registering, the new queue owns nothing.
        assert!(landed_on(&now, "release", reg(&["beta", "release"])).is_empty());
        // Idempotent, and a no-op for an already-registered queue.
        assert!(migrate_captured_legacy_refs(&mut log, "release", reg(&["beta"])).is_empty());
        assert!(migrate_captured_legacy_refs(&mut log, "beta", reg(&["beta"])).is_empty());
    }

    fn segment() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("trunk".to_owned()),
            Just("release".to_owned()),
            Just("ws".to_owned()),
            "[a-z]{1,4}",
        ]
    }

    fn change_id() -> impl Strategy<Value = String> {
        proptest::collection::vec(segment(), 1..4).prop_map(|s| s.join("/"))
    }

    fn registry() -> impl Strategy<Value = BTreeSet<String>> {
        proptest::collection::btree_set(segment(), 0..4)
    }

    proptest! {
        /// N1 + N2 + N3: the ref any known queue writes parses back to that
        /// queue and change, under any registry that knows the queue.
        #[test]
        fn round_trip_and_stability(q in segment(), c in change_id(), r1 in registry(), r2 in registry()) {
            let mut r1 = r1;
            let mut r2 = r2;
            if q != TRUNK {
                r1.insert(q.clone());
                r2.insert(q.clone());
            }
            let name = queue_ref(&q, &ChangeId::new(&c));
            for r in [&r1, &r2] {
                let p = parse_landed_ref(&name, |s| r.contains(s)).unwrap();
                prop_assert_eq!(p.queue, q.as_str());
                prop_assert_eq!(p.change, c.as_str());
                prop_assert_eq!(p.layout, RefLayout::Current);
            }
        }

        /// N4: distinct (queue, change) pairs never share a ref.
        #[test]
        fn injective(q1 in segment(), c1 in change_id(), q2 in segment(), c2 in change_id()) {
            let a = queue_ref(&q1, &ChangeId::new(&c1));
            let b = queue_ref(&q2, &ChangeId::new(&c2));
            prop_assert_eq!(a == b, q1 == q2 && c1 == c2);
        }

        /// N6: registering a queue after the migration changes no owner and
        /// gives the new queue no landings.
        #[test]
        fn migration_then_registration_preserves_owners(
            names in proptest::collection::btree_set(change_id(), 1..6),
            r in registry(),
            nq in segment(),
        ) {
            prop_assume!(nq != TRUNK && !r.contains(&nq));
            let mut log = OpLog::new();
            for n in &names {
                log.set_ref(format!("public/{n}"), Some(CommitId::new(n.clone())), None);
            }
            let mut queues: Vec<String> = r.iter().cloned().collect();
            queues.push(TRUNK.to_owned());
            let snapshot = |log: &OpLog, known: &BTreeSet<String>| -> BTreeMap<String, BTreeMap<String, CommitId>> {
                let now = log.refs_now();
                queues
                    .iter()
                    .map(|q| {
                        let m = landed_on(&now, q, |s| known.contains(s))
                            .into_iter()
                            .map(|(c, l)| (c.to_owned(), l.tip.clone()))
                            .collect();
                        (q.clone(), m)
                    })
                    .collect()
            };
            let before = snapshot(&log, &r);
            migrate_captured_legacy_refs(&mut log, &nq, |s| r.contains(s));
            let mut r2 = r.clone();
            r2.insert(nq.clone());
            prop_assert_eq!(snapshot(&log, &r2), before);
            let now = log.refs_now();
            prop_assert!(landed_on(&now, &nq, |s| r2.contains(s)).is_empty());
        }
    }
}
