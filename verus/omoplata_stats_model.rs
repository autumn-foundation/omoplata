// Machine-checked model of how the trial journal is counted (ADR-0036).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// The journal is a sequence of events and the tally is a fold over it. The
// numbers decide whether the project goes on, so this model proves that they
// cannot be moved by how often a command ran:
//
//   Z1  every counted merge is in exactly one tier, so the tiers add up to the
//       total -> `z1_*`
//   Z2  a merge or flag that is recorded again changes nothing, at any later
//       point -> `z2_*`
//   Z3  a flag's verdict is the last one given, and the correct flags are among
//       the judged ones -> `z3_*`
//   Z4  corruption that was found and not dismissed since means stop, whatever
//       else is in the journal; and without a check the answer is "no data",
//       never "continue" -> `z4_*`
//   Z5  a share is never both good enough to continue and bad enough to stop, a
//       better share never gets a worse verdict, and the arithmetic does not
//       overflow -> `z5_*`, `judge_exec`
//
// Keys, flag ids and incident ids are opaque ints. The shipping functions
// (`tally` and `Target::judge` in `crates/omoplata-work/src/stats.rs`) are not
// themselves verified; their unit and property tests check the same properties.
// No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

pub struct Merge {
    pub key: int,
    pub line_conflicts: nat,
    pub conflicts: nat,
}

pub enum Event {
    Merge(Merge),
    Flag(int),
    Judged(int, bool),
    Check,
    Incident(int, bool),
    Dismissed(int),
}

pub struct Tally {
    pub merges: Seq<Merge>,
    pub flags: Seq<int>,
    pub verdicts: IMap<int, bool>,
    pub checks: nat,
    /// Whether each incident that still counts is corruption.
    pub open: IMap<int, bool>,
}

pub enum Tier {
    Commutation,
    Structural,
    Conflict,
}

pub enum Verdict {
    Continue,
    Between,
    Stop,
    NoData,
}

pub open spec fn has_merge(t: Tally, key: int) -> bool {
    exists|i: int| 0 <= i < t.merges.len() && #[trigger] t.merges[i].key == key
}

pub open spec fn has_flag(t: Tally, id: int) -> bool {
    exists|i: int| 0 <= i < t.flags.len() && #[trigger] t.flags[i] == id
}

pub open spec fn empty() -> Tally {
    Tally {
        merges: Seq::empty(),
        flags: Seq::empty(),
        verdicts: IMap::empty(),
        checks: 0,
        open: IMap::empty(),
    }
}

/// One event of `tally`'s loop.
pub open spec fn step(t: Tally, e: Event) -> Tally {
    match e {
        Event::Merge(m) => if has_merge(t, m.key) { t } else {
            Tally { merges: t.merges.push(m), ..t }
        },
        Event::Flag(id) => if has_flag(t, id) { t } else {
            Tally { flags: t.flags.push(id), ..t }
        },
        Event::Judged(id, correct) => Tally { verdicts: t.verdicts.insert(id, correct), ..t },
        Event::Check => Tally { checks: t.checks + 1, ..t },
        Event::Incident(id, corruption) => Tally { open: t.open.insert(id, corruption), ..t },
        Event::Dismissed(id) => Tally { open: t.open.remove(id), ..t },
    }
}

pub open spec fn tally(events: Seq<Event>) -> Tally
    decreases events.len(),
{
    if events.len() == 0 { empty() } else { step(tally(events.drop_last()), events.last()) }
}

// ---------------------------------------------------------------------------
// Z1: tiers
// ---------------------------------------------------------------------------

pub open spec fn tier(m: Merge) -> Tier {
    if m.conflicts > 0 {
        Tier::Conflict
    } else if m.line_conflicts > 0 {
        Tier::Structural
    } else {
        Tier::Commutation
    }
}

pub open spec fn in_tier(merges: Seq<Merge>, want: Tier) -> nat
    decreases merges.len(),
{
    if merges.len() == 0 {
        0
    } else {
        in_tier(merges.drop_last(), want) + if tier(merges.last()) == want { 1nat } else { 0nat }
    }
}

pub proof fn z1_tiers_add_up(merges: Seq<Merge>)
    ensures
        in_tier(merges, Tier::Commutation) + in_tier(merges, Tier::Structural) + in_tier(
            merges,
            Tier::Conflict,
        ) == merges.len(),
    decreases merges.len(),
{
    if merges.len() > 0 {
        z1_tiers_add_up(merges.drop_last());
    }
}

/// A file git would have merged never raises the share that is judged: tier 1
/// is in neither its numerator nor its denominator.
pub proof fn z1_line_merges_do_not_flatter(merges: Seq<Merge>, m: Merge)
    requires
        m.line_conflicts == 0,
        m.conflicts == 0,
    ensures
        in_tier(merges.push(m), Tier::Structural) == in_tier(merges, Tier::Structural),
        in_tier(merges.push(m), Tier::Conflict) == in_tier(merges, Tier::Conflict),
{
    assert(merges.push(m).drop_last() =~= merges);
}

// ---------------------------------------------------------------------------
// Z2: recording again
// ---------------------------------------------------------------------------

pub open spec fn seen(t: Tally, e: Event) -> bool {
    match e {
        Event::Merge(m) => has_merge(t, m.key),
        Event::Flag(id) => has_flag(t, id),
        _ => false,
    }
}

proof fn seen_stays(t: Tally, e: Event, next: Event)
    requires
        seen(t, e),
    ensures
        seen(step(t, next), e),
{
    let after = step(t, next);
    match e {
        Event::Merge(m) => {
            let i = choose|i: int| 0 <= i < t.merges.len() && #[trigger] t.merges[i].key == m.key;
            assert(after.merges[i].key == m.key);
        },
        Event::Flag(id) => {
            let i = choose|i: int| 0 <= i < t.flags.len() && #[trigger] t.flags[i] == id;
            assert(after.flags[i] == id);
        },
        _ => {},
    }
}

proof fn seen_once_recorded(t: Tally, e: Event)
    requires
        e is Merge || e is Flag,
    ensures
        seen(step(t, e), e),
{
    let after = step(t, e);
    match e {
        Event::Merge(m) => if !has_merge(t, m.key) {
            assert(after.merges[t.merges.len() as int].key == m.key);
        },
        Event::Flag(id) => if !has_flag(t, id) {
            assert(after.flags[t.flags.len() as int] == id);
        },
        _ => {},
    }
}

proof fn seen_from(events: Seq<Event>, at: int)
    requires
        0 <= at < events.len(),
        events[at] is Merge || events[at] is Flag,
    ensures
        seen(tally(events), events[at]),
    decreases events.len(),
{
    let before = events.drop_last();
    if at == events.len() - 1 {
        seen_once_recorded(tally(before), events[at]);
    } else {
        seen_from(before, at);
        seen_stays(tally(before), events[at], events.last());
    }
}

pub proof fn z2_recording_again_changes_nothing(events: Seq<Event>, at: int)
    requires
        0 <= at < events.len(),
        events[at] is Merge || events[at] is Flag,
    ensures
        tally(events.push(events[at])) == tally(events),
{
    assert(events.push(events[at]).drop_last() =~= events);
    seen_from(events, at);
}

// ---------------------------------------------------------------------------
// Z3: verdicts on flags
// ---------------------------------------------------------------------------

pub open spec fn flags_with(t: Tally, flags: Seq<int>, correct: bool) -> nat
    decreases flags.len(),
{
    if flags.len() == 0 {
        0
    } else {
        flags_with(t, flags.drop_last(), correct) + if t.verdicts.contains_key(flags.last())
            && t.verdicts[flags.last()] == correct { 1nat } else { 0nat }
    }
}

/// `events` from `at` on do not judge flag `id`.
pub open spec fn unjudged_after(events: Seq<Event>, at: int, id: int) -> bool {
    forall|i: int| at < i < events.len() ==> !(#[trigger] events[i] matches Event::Judged(f, _) && f == id)
}

pub proof fn z3_the_last_verdict_counts(events: Seq<Event>, at: int, id: int, correct: bool)
    requires
        0 <= at < events.len(),
        events[at] == Event::Judged(id, correct),
        unjudged_after(events, at, id),
    ensures
        tally(events).verdicts.contains_key(id),
        tally(events).verdicts[id] == correct,
    decreases events.len(),
{
    if at < events.len() - 1 {
        let before = events.drop_last();
        assert forall|i: int| at < i < before.len() implies !(#[trigger] before[i] matches Event::Judged(
            f,
            _,
        ) && f == id) by {
            assert(before[i] == events[i]);
        }
        z3_the_last_verdict_counts(before, at, id, correct);
        let last = events[events.len() - 1];
        assert(!(last matches Event::Judged(f, _) && f == id));
    }
}

pub proof fn z3_correct_flags_are_judged_flags(t: Tally, flags: Seq<int>)
    ensures
        flags_with(t, flags, true) + flags_with(t, flags, false) <= flags.len(),
    decreases flags.len(),
{
    if flags.len() > 0 {
        z3_correct_flags_are_judged_flags(t, flags.drop_last());
    }
}

// ---------------------------------------------------------------------------
// Z4: corruption
// ---------------------------------------------------------------------------

pub open spec fn corrupt(t: Tally) -> bool {
    exists|id: int| #[trigger] t.open.contains_key(id) && t.open[id]
}

pub open spec fn corruption_verdict(t: Tally) -> Verdict {
    if corrupt(t) {
        Verdict::Stop
    } else if t.checks == 0 {
        Verdict::NoData
    } else {
        Verdict::Continue
    }
}

/// `Tally::verdict`: `None` while the trial runs. `merges` and `flags` are the
/// verdicts on the two shares.
pub open spec fn verdict(t: Tally, merges: Verdict, flags: Verdict, days: nat) -> Option<Verdict> {
    let corruption = corruption_verdict(t);
    let any = |v: Verdict| corruption == v || merges == v || flags == v;
    if corruption == Verdict::Stop {
        Some(Verdict::Stop)
    } else if days < 30 {
        None
    } else if any(Verdict::Stop) {
        Some(Verdict::Stop)
    } else if any(Verdict::NoData) {
        Some(Verdict::NoData)
    } else if any(Verdict::Between) {
        Some(Verdict::Between)
    } else {
        Some(Verdict::Continue)
    }
}

/// The events after `at` neither dismiss incident `id` nor report it as
/// something milder.
pub open spec fn stands(events: Seq<Event>, at: int, id: int) -> bool {
    forall|i: int| at < i < events.len() ==> {
        &&& #[trigger] events[i] != Event::Dismissed(id)
        &&& events[i] != Event::Incident(id, false)
    }
}

proof fn found_stays(events: Seq<Event>, at: int, id: int)
    requires
        0 <= at < events.len(),
        events[at] == Event::Incident(id, true),
        stands(events, at, id),
    ensures
        tally(events).open.contains_key(id),
        tally(events).open[id],
    decreases events.len(),
{
    if at < events.len() - 1 {
        let before = events.drop_last();
        assert forall|i: int| at < i < before.len() implies #[trigger] before[i]
            != Event::Dismissed(id) && before[i] != Event::Incident(id, false) by {
            assert(before[i] == events[i]);
        }
        found_stays(before, at, id);
        let last = events[events.len() - 1];
        assert(last != Event::Dismissed(id) && last != Event::Incident(id, false));
    }
}

pub proof fn z4_standing_corruption_always_stops(
    events: Seq<Event>,
    at: int,
    id: int,
    merges: Verdict,
    flags: Verdict,
    days: nat,
)
    requires
        0 <= at < events.len(),
        events[at] == Event::Incident(id, true),
        stands(events, at, id),
    ensures
        verdict(tally(events), merges, flags, days) == Some(Verdict::Stop),
{
    found_stays(events, at, id);
    assert(corrupt(tally(events)));
}

pub proof fn z4_silence_never_continues(t: Tally, merges: Verdict, flags: Verdict, days: nat)
    requires
        t.checks == 0,
    ensures
        corruption_verdict(t) != Verdict::Continue,
        verdict(t, merges, flags, days) != Some(Verdict::Continue),
{
}

pub proof fn z4_continue_needs_every_target(t: Tally, merges: Verdict, flags: Verdict, days: nat)
    requires
        verdict(t, merges, flags, days) == Some(Verdict::Continue),
    ensures
        days >= 30,
        !corrupt(t),
        t.checks > 0,
        merges == Verdict::Continue,
        flags == Verdict::Continue,
{
}

// ---------------------------------------------------------------------------
// Z5: shares
// ---------------------------------------------------------------------------

pub open spec fn judge(good: nat, total: nat, go: nat, stop: nat) -> Verdict {
    if total == 0 {
        Verdict::NoData
    } else if good * 100 >= go * total {
        Verdict::Continue
    } else if good * 100 < stop * total {
        Verdict::Stop
    } else {
        Verdict::Between
    }
}

pub open spec fn rank(v: Verdict) -> int {
    match v {
        Verdict::Stop => 0,
        Verdict::Between => 1,
        Verdict::Continue => 2,
        Verdict::NoData => -1,
    }
}

pub proof fn z5_never_both(good: nat, total: nat, go: nat, stop: nat)
    requires
        total > 0,
        stop <= go,
    ensures
        !(good * 100 >= go * total && good * 100 < stop * total),
{
    assert(stop * total <= go * total) by (nonlinear_arith)
        requires
            stop <= go,
    ;
}

pub proof fn z5_better_is_never_worse(a: nat, b: nat, total: nat, go: nat, stop: nat)
    requires
        a <= b,
        total > 0,
        stop <= go,
    ensures
        rank(judge(a, total, go, stop)) <= rank(judge(b, total, go, stop)),
{
    z5_never_both(a, total, go, stop);
    z5_never_both(b, total, go, stop);
}

/// `Target::judge`, with its casts.
pub fn judge_exec(good: u64, total: u64, go: u64, stop: u64) -> (v: Verdict)
    ensures
        v == judge(good as nat, total as nat, go as nat, stop as nat),
{
    if total == 0 {
        return Verdict::NoData;
    }
    assert(good as int * 100 <= u64::MAX as int * 100);
    assert(go as int * total as int <= u64::MAX as int * u64::MAX as int) by (nonlinear_arith)
        requires
            0 <= go <= u64::MAX,
            0 <= total <= u64::MAX,
    ;
    assert(stop as int * total as int <= u64::MAX as int * u64::MAX as int) by (nonlinear_arith)
        requires
            0 <= stop <= u64::MAX,
            0 <= total <= u64::MAX,
    ;
    if good as u128 * 100 >= go as u128 * total as u128 {
        Verdict::Continue
    } else if (good as u128 * 100) < stop as u128 * total as u128 {
        Verdict::Stop
    } else {
        Verdict::Between
    }
}

fn main() {
}

} // verus!
