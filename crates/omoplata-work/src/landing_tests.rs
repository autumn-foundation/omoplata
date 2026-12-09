use super::*;
use omoplata_identity::ChangeId;
use proptest::prelude::*;

fn sid(s: &str) -> SubmissionId {
    SubmissionId::new(s)
}

fn landed(message: &str) -> EntryOutcome {
    EntryOutcome::Landed {
        message: message.to_owned(),
        carried: 0,
        batch: 1,
    }
}

fn subs_of(batch: &[&PendingEntry]) -> Vec<String> {
    batch.iter().map(|e| e.submission.to_string()).collect()
}

#[test]
fn batch_is_the_head_and_the_same_queue_entries_right_behind_it() {
    let mut q = LandingQueue::new();
    for (s, queue) in [
        ("a", "trunk"),
        ("b", "trunk"),
        ("c", "trunk"),
        ("d", "release"),
        ("e", "trunk"),
    ] {
        q.enqueue(sid(s), queue).unwrap();
    }
    // Unfiltered: the run stops at the first entry of another queue (D3), so
    // `e` never lands ahead of the older `d`.
    assert_eq!(subs_of(&q.batch(None, 8)), ["a", "b", "c"]);
    // At most `max` entries (D4); `max` 0 still lands the head alone.
    assert_eq!(subs_of(&q.batch(None, 2)), ["a", "b"]);
    assert_eq!(subs_of(&q.batch(None, 1)), ["a"]);
    assert_eq!(subs_of(&q.batch(None, 0)), ["a"]);
    // Filtered: entries of other queues are not in the filtered order, so
    // the trunk run continues past `d` (D2 is about the filtered order).
    assert_eq!(subs_of(&q.batch(Some("trunk"), 8)), ["a", "b", "c", "e"]);
    assert_eq!(subs_of(&q.batch(Some("release"), 8)), ["d"]);
    assert!(q.batch(Some("nope"), 8).is_empty());
    assert!(LandingQueue::new().batch(None, 8).is_empty());
}

#[test]
fn landed_outcome_without_batch_field_reads_as_landed_alone() {
    // Queue files written before ADR-0025 have no `batch` field.
    let old = r#"{"outcome":"landed","message":"m","carried":0}"#;
    let parsed: EntryOutcome = serde_json::from_str(old).unwrap();
    assert_eq!(parsed, landed("m"));
    // And a lone landing is written without it, as before.
    let json = serde_json::to_string(&landed("m")).unwrap();
    assert!(!json.contains("batch"), "{json}");
}

#[test]
fn enqueue_assigns_increasing_seqs_and_head_is_fifo() {
    let mut q = LandingQueue::new();
    let a = q.enqueue(sid("a"), "trunk").unwrap();
    let b = q.enqueue(sid("b"), "release").unwrap();
    let c = q.enqueue(sid("c"), "trunk").unwrap();
    assert!(a < b && b < c);
    assert_eq!(q.next_seq(), EntrySeq(3));
    assert_eq!(q.head(None).unwrap().submission, sid("a"));
    assert_eq!(q.head(Some("release")).unwrap().submission, sid("b"));
    assert!(q.head(Some("nope")).is_none());
    assert!(q.is_well_formed());
}

#[test]
fn duplicate_enqueue_in_same_queue_is_refused_but_other_queue_is_fine() {
    let mut q = LandingQueue::new();
    let first = q.enqueue(sid("a"), "trunk").unwrap();
    let err = q.enqueue(sid("a"), "trunk").unwrap_err();
    assert!(
        matches!(err, WorkError::AlreadyQueued { seq, .. } if seq == first.0),
        "{err}"
    );
    q.enqueue(sid("a"), "release").unwrap();
    assert_eq!(q.pending().len(), 2);
}

#[test]
fn complete_moves_entry_to_history_once() {
    let mut q = LandingQueue::new();
    let a = q.enqueue(sid("a"), "trunk").unwrap();
    assert!(q.complete(a, landed("ok")));
    assert!(
        !q.complete(a, landed("again")),
        "second completion is a no-op"
    );
    assert!(q.pending().is_empty());
    assert_eq!(q.processed().len(), 1);
    assert_eq!(q.processed()[0].entry.submission, sid("a"));
    // A re-enqueue after landing gets a fresh, larger seq (Q4).
    let again = q.enqueue(sid("a"), "trunk").unwrap();
    assert!(again > a);
}

#[test]
fn dequeue_withdraws_and_then_complete_is_noop() {
    let mut q = LandingQueue::new();
    let a = q.enqueue(sid("a"), "trunk").unwrap();
    let e = q.dequeue(&sid("a"), "trunk").unwrap();
    assert_eq!(e.seq, a);
    assert!(!q.complete(a, landed("x")));
    assert!(q.processed().is_empty());
    assert!(matches!(
        q.dequeue(&sid("a"), "trunk"),
        Err(WorkError::NotQueued { .. })
    ));
}

#[test]
fn history_is_bounded() {
    let mut q = LandingQueue::new();
    for i in 0..(HISTORY_LIMIT + 5) {
        let s = q.enqueue(sid(&format!("s{i}")), "trunk").unwrap();
        q.complete(
            s,
            EntryOutcome::Refused {
                reason: "no".into(),
            },
        );
    }
    assert_eq!(q.processed().len(), HISTORY_LIMIT);
    assert_eq!(q.processed()[0].entry.submission, sid("s5"));
}

#[test]
fn save_load_round_trip_and_missing_file_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lq.json");
    assert_eq!(LandingQueue::load(&path).unwrap(), LandingQueue::new());
    let mut q = LandingQueue::new();
    let a = q.enqueue(sid("a"), "trunk").unwrap();
    q.enqueue(sid("b"), "trunk").unwrap();
    q.complete(
        a,
        EntryOutcome::Refused {
            reason: "validator".into(),
        },
    );
    q.save(&path).unwrap();
    assert_eq!(LandingQueue::load(&path).unwrap(), q);
}

#[test]
fn load_refuses_a_malformed_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lq.json");
    // Out of order, and a seq at/after next_seq.
    let bad = r#"{"next_seq":1,"pending":[
        {"seq":3,"submission":"a","queue":"trunk"},
        {"seq":2,"submission":"b","queue":"trunk"}]}"#;
    std::fs::write(&path, bad).unwrap();
    assert!(matches!(
        LandingQueue::load(&path),
        Err(WorkError::Decode(_))
    ));
    let dup = r#"{"next_seq":5,"pending":[
        {"seq":1,"submission":"a","queue":"trunk"},
        {"seq":2,"submission":"a","queue":"trunk"}]}"#;
    std::fs::write(&path, dup).unwrap();
    assert!(LandingQueue::load(&path).is_err());
}

#[test]
fn mutate_locked_persists_and_discards_on_error() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    LandingQueue::mutate_locked(&repo, |q| q.enqueue(sid("a"), "trunk")).unwrap();
    let err = LandingQueue::mutate_locked(&repo, |q| {
        q.enqueue(sid("b"), "trunk")?;
        q.enqueue(sid("a"), "trunk")
    });
    assert!(err.is_err());
    let q = LandingQueue::load(LandingQueue::path_in(&repo)).unwrap();
    assert_eq!(q.pending().len(), 1, "failed mutation saved nothing");
}

fn refs(pairs: &[(&str, &str)]) -> BTreeMap<String, CommitId> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), CommitId::new(*v)))
        .collect()
}

fn sub(id: &str, changes: &[&str]) -> Submission {
    Submission::new(
        sid(id),
        "t",
        changes.iter().map(|c| ChangeId::new(*c)).collect(),
        "me",
    )
}

#[test]
fn is_landed_at_tip_requires_every_change_at_its_tip() {
    let none = |_: &str| false;
    let rel_q = |q: &str| q == "release";
    let s = sub("s", &["ws/a", "ws/b"]);
    let r = refs(&[
        ("ws/a", "1"),
        ("ws/b", "2"),
        ("public/trunk/ws/a", "1"),
        ("public/trunk/ws/b", "2"),
    ]);
    assert!(is_landed_at_tip(&r, &s, "trunk", none));
    assert!(!is_landed_at_tip(&r, &s, "release", none));
    // A change moved after landing: not landed at its current tip.
    let moved = refs(&[
        ("ws/a", "9"),
        ("ws/b", "2"),
        ("public/trunk/ws/a", "1"),
        ("public/trunk/ws/b", "2"),
    ]);
    assert!(!is_landed_at_tip(&moved, &s, "trunk", none));
    let rel = refs(&[("ws/a", "1"), ("public/release/ws/a", "1")]);
    assert!(is_landed_at_tip(
        &rel,
        &sub("r", &["ws/a"]),
        "release",
        rel_q
    ));
    assert!(!is_landed_at_tip(&r, &sub("empty", &[]), "trunk", none));
    // A landing recorded by a pre-ADR-0022 runner is recovered too, but only
    // when the old-shape ref really is trunk's.
    let legacy = refs(&[("ws/a", "1"), ("public/ws/a", "1")]);
    assert!(is_landed_at_tip(
        &legacy,
        &sub("l", &["ws/a"]),
        "trunk",
        none
    ));
    let ws_queue = |q: &str| q == "ws";
    assert!(!is_landed_at_tip(
        &legacy,
        &sub("l", &["ws/a"]),
        "trunk",
        ws_queue
    ));
}

#[test]
fn queued_tips_collects_pending_tips_for_one_queue() {
    let mut q = LandingQueue::new();
    q.enqueue(sid("s1"), "trunk").unwrap();
    q.enqueue(sid("s2"), "release").unwrap();
    q.enqueue(sid("ghost"), "trunk").unwrap();
    let subs: BTreeMap<_, _> = [sub("s1", &["ws/a", "ws/none"]), sub("s2", &["ws/b"])]
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();
    let r = refs(&[("ws/a", "1"), ("ws/b", "2")]);
    let trunk = queued_tips(&q, "trunk", &r, &subs);
    assert_eq!(trunk, std::iter::once(CommitId::new("1")).collect());
    let rel = queued_tips(&q, "release", &r, &subs);
    assert_eq!(rel, std::iter::once(CommitId::new("2")).collect());
}

#[derive(Debug, Clone)]
enum Op {
    Enqueue(u8, bool),
    Dequeue(u8, bool),
    CompleteHead(Option<bool>),
    CompleteBatch(Option<bool>, usize, usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0u8..6, any::<bool>()).prop_map(|(s, q)| Op::Enqueue(s, q)),
        (0u8..6, any::<bool>()).prop_map(|(s, q)| Op::Dequeue(s, q)),
        proptest::option::of(any::<bool>()).prop_map(Op::CompleteHead),
        (proptest::option::of(any::<bool>()), 0usize..6, 0usize..6)
            .prop_map(|(f, max, cut)| Op::CompleteBatch(f, max, cut)),
    ]
}

fn qname(release: bool) -> &'static str {
    if release {
        "release"
    } else {
        "trunk"
    }
}

proptest! {
    /// Q1-Q5 hold along any sequence of operations: the record stays
    /// well-formed, the head is the smallest pending seq, a completed seq
    /// never returns, and completing the head shrinks what is pending.
    #[test]
    fn invariants_hold_under_any_operation_sequence(ops in proptest::collection::vec(op(), 0..60)) {
        let mut q = LandingQueue::new();
        let mut done = std::collections::BTreeSet::new();
        for op in ops {
            match op {
                Op::Enqueue(s, r) => {
                    let before = q.next_seq();
                    if let Ok(seq) = q.enqueue(sid(&s.to_string()), qname(r)) {
                        prop_assert_eq!(seq, before);
                        prop_assert!(!done.contains(&seq));
                    }
                }
                Op::Dequeue(s, r) => {
                    let _ = q.dequeue(&sid(&s.to_string()), qname(r));
                }
                Op::CompleteHead(filter) => {
                    let filter = filter.map(qname);
                    let before = q.pending_in(filter).count();
                    if let Some(head) = q.head(filter).cloned() {
                        let min = q.pending_in(filter).map(|e| e.seq).min();
                        prop_assert_eq!(Some(head.seq), min);
                        prop_assert!(q.complete(head.seq, landed("ok")));
                        prop_assert_eq!(q.pending_in(filter).count(), before - 1);
                        done.insert(head.seq);
                    }
                }
                Op::CompleteBatch(filter, max, cut) => {
                    let filter = filter.map(qname);
                    let order: Vec<PendingEntry> = q.pending_in(filter).cloned().collect();
                    let batch: Vec<PendingEntry> = q.batch(filter, max).into_iter().cloned().collect();
                    // D1: empty exactly when nothing matches; else starts at the head.
                    prop_assert_eq!(batch.is_empty(), order.is_empty());
                    if let Some(first) = batch.first() {
                        prop_assert_eq!(Some(first), q.head(filter));
                        // D2: a prefix of the filtered order. D3: one queue. D4: bounded.
                        prop_assert_eq!(&batch[..], &order[..batch.len()]);
                        prop_assert!(batch.iter().all(|e| e.queue == first.queue));
                        prop_assert!(batch.len() <= max.max(1));
                        // Maximal: stopped by the bound, the end, or another queue.
                        if batch.len() < max.max(1) {
                            if let Some(next) = order.get(batch.len()) {
                                prop_assert_ne!(&next.queue, &first.queue);
                            }
                        }
                        // D5: the runner completes a non-empty prefix of the
                        // batch (bisection or trimming); that shrinks pending.
                        let keep = 1 + cut % batch.len();
                        let before = q.pending().len();
                        for e in &batch[..keep] {
                            prop_assert!(q.complete(e.seq, landed("ok")));
                            done.insert(e.seq);
                        }
                        prop_assert_eq!(q.pending().len(), before - keep);
                    }
                }
            }
            prop_assert!(q.is_well_formed());
            for e in q.pending() {
                prop_assert!(!done.contains(&e.seq));
            }
        }
    }
}
