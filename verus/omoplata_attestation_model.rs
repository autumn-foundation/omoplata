// Machine-checked model of the **attested approval gate** (ADR-0018): the
// queue gate of ADR-0015 with `require_attested`, and the evidence it counts.
//
// Verified by the Verus binary via `cargo xtask verus verify`, NOT by plain `cargo`
// (this directory is outside the cargo workspace on purpose; see README.md).
//
// WHAT THIS IS. A model of `AttestedReviewers::verify` and
// `ReviewerKeyring::add` (crates/omoplata-work/src/keyring.rs) and of
// `QueuePolicy::check_approval_with` (crates/omoplata-work/src/queue.rs).
// Signature checking itself is ed25519 (`ed25519-dalek`'s `verify_strict`)
// and is NOT modelled: each attestation carries `sig_ok`, the verdict of
// verifying it over the submission's *current* statement (id, author, change
// tips, reviewer). The theorems are what a landing authority relies on when a
// queue is `--attested`:
//
//   * A7 (attested soundness): a passing attested gate with threshold `n`
//     means at least `n` distinct recorded, eligible reviewers, each with an
//     attestation that names them, is signed by a key the authority trusts
//     for *them*, and verifies over the current content.
//                                               -> `a7_attested_sound`
//   * A8 (strictly stronger): whatever the evidence, the attested gate
//     passing implies the plain ADR-0015 gate passes.
//                                               -> `a8_attested_implies_plain`
//   * A9 (legacy equivalence): a queue that does not require attestation
//     ignores the evidence entirely; it is exactly the ADR-0015 gate.
//                                               -> `a9_unattested_is_plain`
//   * A10 (forgeries are inert): adding an attestation that is untrusted for
//     its reviewer or does not verify never changes the attested set, so never
//     changes any verdict.                       -> `a10_forgery_inert`
//   * A11 (fail-closed): with no evidence, an attested queue that requires
//     approval refuses.                          -> `a11_no_evidence_refuses`
//   * A12 (one key, one person): `ReviewerKeyring::add` keeps every key owned
//     by at most one reviewer, so distinct attested reviewers were vouched for
//     by distinct keys: one signer can never count twice.
//                                               -> `a12_keyring_add_unique`,
//                                                  `a12_distinct_signers`
//   * A13 (executable gate): `check_approval_attested` computes exactly the
//     spec gate.                                 -> `check_approval_attested`
//
// Reviewers and keys are opaque integer tokens (`u64`); only equality is used.
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

use vstd::prelude::*;

verus! {

type Reviewers = Seq<u64>;

/// One stored attestation: who it names, which key signed it, and whether the
/// signature verifies over the submission's current statement.
pub struct Att {
    pub reviewer: u64,
    pub key: u64,
    pub sig_ok: bool,
}

/// The keyring: trusted `(reviewer, key)` pairs.
type Keyring = ISet<(u64, u64)>;

/// `AttestedReviewers::verify`: recorded approvers with at least one
/// attestation naming them, by a key trusted for them, that verifies.
spec fn witnessed(atts: Seq<Att>, trusted: Keyring, r: u64, i: int) -> bool {
    0 <= i < atts.len() && atts[i].reviewer == r && trusted.contains((r, atts[i].key))
        && atts[i].sig_ok
}

spec fn attested(atts: Seq<Att>, rs: Reviewers, trusted: Keyring) -> ISet<u64> {
    ISet::new(|r: u64| rs.contains(r) && exists|i: int| witnessed(atts, trusted, r, i))
}

spec fn eligible(x: u64, author: u64, exclude_author: bool) -> bool {
    !exclude_author || x != author
}

spec fn vouched(x: u64, require_attested: bool, att: ISet<u64>) -> bool {
    !require_attested || att.contains(x)
}

spec fn effective_min(min: u64) -> nat {
    if min == 0 {
        1
    } else {
        min as nat
    }
}

/// ADR-0015's counted approvals (the plain gate).
spec fn counted(rs: Reviewers, author: u64, exclude_author: bool) -> Reviewers
    decreases rs.len(),
{
    if rs.len() == 0 {
        Seq::empty()
    } else {
        let p = counted(rs.drop_last(), author, exclude_author);
        if eligible(rs.last(), author, exclude_author) {
            p.push(rs.last())
        } else {
            p
        }
    }
}

/// ADR-0018's counted approvals: eligible and, when required, attested.
spec fn counted_a(
    rs: Reviewers,
    author: u64,
    exclude_author: bool,
    require_attested: bool,
    att: ISet<u64>,
) -> Reviewers
    decreases rs.len(),
{
    if rs.len() == 0 {
        Seq::empty()
    } else {
        let p = counted_a(rs.drop_last(), author, exclude_author, require_attested, att);
        if eligible(rs.last(), author, exclude_author) && vouched(
            rs.last(),
            require_attested,
            att,
        ) {
            p.push(rs.last())
        } else {
            p
        }
    }
}

/// The ADR-0015 gate (`check_approval` on an unattested policy).
spec fn gate(
    require: bool,
    min: u64,
    required: Seq<u64>,
    exclude_author: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
) -> bool {
    !require || {
        &&& approved
        &&& counted(rs, author, exclude_author).len() >= effective_min(min)
        &&& forall|j: int|
            #![trigger required[j]]
            0 <= j < required.len() ==> rs.contains(required[j]) && eligible(
                required[j],
                author,
                exclude_author,
            )
    }
}

/// The ADR-0018 gate (`check_approval_with`).
spec fn gate_a(
    require: bool,
    min: u64,
    required: Seq<u64>,
    exclude_author: bool,
    require_attested: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
    att: ISet<u64>,
) -> bool {
    !require || {
        &&& approved
        &&& counted_a(rs, author, exclude_author, require_attested, att).len() >= effective_min(
            min,
        )
        &&& forall|j: int|
            #![trigger required[j]]
            0 <= j < required.len() ==> rs.contains(required[j]) && eligible(
                required[j],
                author,
                exclude_author,
            ) && vouched(required[j], require_attested, att)
    }
}

/// Everything counted is a recorded, eligible, vouched-for approver.
proof fn lemma_counted_a_members(
    rs: Reviewers,
    author: u64,
    excl: bool,
    areq: bool,
    att: ISet<u64>,
)
    ensures
        forall|i: int|
            0 <= i < counted_a(rs, author, excl, areq, att).len() ==> {
                let x = #[trigger] counted_a(rs, author, excl, areq, att)[i];
                &&& rs.contains(x)
                &&& eligible(x, author, excl)
                &&& vouched(x, areq, att)
            },
    decreases rs.len(),
{
    if rs.len() > 0 {
        let d = rs.drop_last();
        lemma_counted_a_members(d, author, excl, areq, att);
        let c = counted_a(rs, author, excl, areq, att);
        let p = counted_a(d, author, excl, areq, att);
        assert forall|i: int| 0 <= i < c.len() implies rs.contains(#[trigger] c[i]) && eligible(
            c[i],
            author,
            excl,
        ) && vouched(c[i], areq, att) by {
            if i < p.len() {
                assert(c[i] == p[i]);
                let k = choose|k: int| 0 <= k < d.len() && d[k] == p[i];
                assert(rs[k] == d[k]);
            } else {
                assert(c[i] == rs.last());
                assert(rs[rs.len() - 1] == rs.last());
            }
        }
    }
}

/// Counting a duplicate-free list yields a duplicate-free list.
proof fn lemma_counted_a_distinct(
    rs: Reviewers,
    author: u64,
    excl: bool,
    areq: bool,
    att: ISet<u64>,
)
    requires
        rs.no_duplicates(),
    ensures
        counted_a(rs, author, excl, areq, att).no_duplicates(),
    decreases rs.len(),
{
    if rs.len() > 0 {
        let d = rs.drop_last();
        assert forall|i: int, j: int| 0 <= i < d.len() && 0 <= j < d.len() && i != j implies d[i]
            != d[j] by {
            assert(d[i] == rs[i] && d[j] == rs[j]);
        }
        lemma_counted_a_distinct(d, author, excl, areq, att);
        lemma_counted_a_members(d, author, excl, areq, att);
        let p = counted_a(d, author, excl, areq, att);
        if eligible(rs.last(), author, excl) && vouched(rs.last(), areq, att) {
            let c = p.push(rs.last());
            assert(!d.contains(rs.last())) by {
                if d.contains(rs.last()) {
                    let k = choose|k: int| 0 <= k < d.len() && d[k] == rs.last();
                    assert(rs[k] == rs[rs.len() - 1]);
                }
            }
            assert forall|i: int, j: int|
                0 <= i < c.len() && 0 <= j < c.len() && i != j implies c[i] != c[j] by {
                if i < p.len() && j < p.len() {
                    assert(c[i] == p[i] && c[j] == p[j]);
                } else if i < p.len() {
                    assert(c[i] == p[i]);
                    assert(d.contains(p[i]));
                } else {
                    assert(c[j] == p[j]);
                    assert(d.contains(p[j]));
                }
            }
        }
    }
}

/// The attested count never exceeds the plain count.
proof fn lemma_counted_a_le(rs: Reviewers, author: u64, excl: bool, areq: bool, att: ISet<u64>)
    ensures
        counted_a(rs, author, excl, areq, att).len() <= counted(rs, author, excl).len(),
    decreases rs.len(),
{
    if rs.len() > 0 {
        lemma_counted_a_le(rs.drop_last(), author, excl, areq, att);
    }
}

/// Without `require_attested`, the attested count IS the plain count.
proof fn lemma_counted_a_plain(rs: Reviewers, author: u64, excl: bool, att: ISet<u64>)
    ensures
        counted_a(rs, author, excl, false, att) == counted(rs, author, excl),
    decreases rs.len(),
{
    if rs.len() > 0 {
        lemma_counted_a_plain(rs.drop_last(), author, excl, att);
    }
}

/// With `require_attested` and no evidence, nothing counts.
proof fn lemma_counted_a_empty(rs: Reviewers, author: u64, excl: bool)
    ensures
        counted_a(rs, author, excl, true, ISet::empty()).len() == 0,
    decreases rs.len(),
{
    if rs.len() > 0 {
        lemma_counted_a_empty(rs.drop_last(), author, excl);
    }
}

/// A7: a passing attested gate means enough distinct, recorded, eligible
/// reviewers, each witnessed by a trusted, verifying attestation.
proof fn a7_attested_sound(
    min: u64,
    required: Seq<u64>,
    excl: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
    atts: Seq<Att>,
    trusted: Keyring,
)
    requires
        rs.no_duplicates(),
        gate_a(true, min, required, excl, true, approved, rs, author, attested(atts, rs, trusted)),
    ensures
        ({
            let c = counted_a(rs, author, excl, true, attested(atts, rs, trusted));
            &&& c.len() >= effective_min(min)
            &&& c.no_duplicates()
            &&& forall|i: int|
                0 <= i < c.len() ==> rs.contains(#[trigger] c[i]) && exists|k: int|
                    witnessed(atts, trusted, c[i], k)
            &&& excl ==> !c.contains(author)
        }),
{
    let att = attested(atts, rs, trusted);
    lemma_counted_a_distinct(rs, author, excl, true, att);
    lemma_counted_a_members(rs, author, excl, true, att);
    let c = counted_a(rs, author, excl, true, att);
    assert forall|i: int| 0 <= i < c.len() implies rs.contains(#[trigger] c[i]) && exists|k: int|
        witnessed(atts, trusted, c[i], k) by {
        assert(att.contains(c[i]));
    }
    if excl && c.contains(author) {
        let k = choose|k: int| 0 <= k < c.len() && c[k] == author;
        assert(eligible(c[k], author, excl));
    }
}

/// A8: the attested gate is at least as strict as the plain gate.
proof fn a8_attested_implies_plain(
    require: bool,
    min: u64,
    required: Seq<u64>,
    excl: bool,
    areq: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
    att: ISet<u64>,
)
    requires
        gate_a(require, min, required, excl, areq, approved, rs, author, att),
    ensures
        gate(require, min, required, excl, approved, rs, author),
{
    lemma_counted_a_le(rs, author, excl, areq, att);
}

/// A9: without `require_attested` the evidence is irrelevant.
proof fn a9_unattested_is_plain(
    require: bool,
    min: u64,
    required: Seq<u64>,
    excl: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
    att: ISet<u64>,
)
    ensures
        gate_a(require, min, required, excl, false, approved, rs, author, att) == gate(
            require,
            min,
            required,
            excl,
            approved,
            rs,
            author,
        ),
{
    lemma_counted_a_plain(rs, author, excl, att);
}

/// A10: an attestation that is untrusted for its reviewer, or does not
/// verify, leaves the attested set (and so every verdict) unchanged.
proof fn a10_forgery_inert(atts: Seq<Att>, rs: Reviewers, trusted: Keyring, f: Att)
    requires
        !(trusted.contains((f.reviewer, f.key)) && f.sig_ok),
    ensures
        attested(atts.push(f), rs, trusted) == attested(atts, rs, trusted),
{
    let q = atts.push(f);
    assert forall|r: u64| #[trigger]
        attested(q, rs, trusted).contains(r) == attested(atts, rs, trusted).contains(r) by {
        if exists|i: int| witnessed(q, trusted, r, i) {
            let i = choose|i: int| witnessed(q, trusted, r, i);
            if i == atts.len() {
                assert(q[i] == f);
            } else {
                assert(q[i] == atts[i]);
                assert(witnessed(atts, trusted, r, i));
            }
        }
        if exists|i: int| witnessed(atts, trusted, r, i) {
            let i = choose|i: int| witnessed(atts, trusted, r, i);
            assert(q[i] == atts[i]);
            assert(witnessed(q, trusted, r, i));
        }
    }
    assert(attested(q, rs, trusted) =~= attested(atts, rs, trusted));
}

/// A10 corollary: so the gate's verdict is unchanged by a forgery.
proof fn a10_forgery_cannot_change_verdict(
    require: bool,
    min: u64,
    required: Seq<u64>,
    excl: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
    atts: Seq<Att>,
    trusted: Keyring,
    f: Att,
)
    requires
        !(trusted.contains((f.reviewer, f.key)) && f.sig_ok),
    ensures
        gate_a(
            require,
            min,
            required,
            excl,
            true,
            approved,
            rs,
            author,
            attested(atts.push(f), rs, trusted),
        ) == gate_a(
            require,
            min,
            required,
            excl,
            true,
            approved,
            rs,
            author,
            attested(atts, rs, trusted),
        ),
{
    a10_forgery_inert(atts, rs, trusted, f);
}

/// A11: no evidence, no landing, on an attested queue requiring approval.
proof fn a11_no_evidence_refuses(
    min: u64,
    required: Seq<u64>,
    excl: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
)
    ensures
        !gate_a(true, min, required, excl, true, approved, rs, author, ISet::empty()),
{
    lemma_counted_a_empty(rs, author, excl);
}

/// The keyring invariant: every key is trusted for at most one reviewer.
spec fn unique_owner(trusted: Keyring) -> bool {
    forall|r1: u64, r2: u64, k: u64|
        #![trigger trusted.contains((r1, k)), trusted.contains((r2, k))]
        trusted.contains((r1, k)) && trusted.contains((r2, k)) ==> r1 == r2
}

/// `ReviewerKeyring::add`: refuse (leave unchanged) a key owned by another.
spec fn keyring_add(trusted: Keyring, r: u64, k: u64) -> Keyring {
    if exists|o: u64| o != r && trusted.contains((o, k)) {
        trusted
    } else {
        trusted.insert((r, k))
    }
}

/// A12: `add` preserves one-key-one-reviewer.
proof fn a12_keyring_add_unique(trusted: Keyring, r: u64, k: u64)
    requires
        unique_owner(trusted),
    ensures
        unique_owner(keyring_add(trusted, r, k)),
        keyring_add(trusted, r, k).contains((r, k)) || exists|o: u64|
            o != r && trusted.contains((o, k)),
{
    let t = keyring_add(trusted, r, k);
    if !exists|o: u64| o != r && trusted.contains((o, k)) {
        assert forall|r1: u64, r2: u64, k2: u64|
            t.contains((r1, k2)) && t.contains((r2, k2)) implies r1 == r2 by {
            if k2 == k {
                if r1 != r {
                    assert(trusted.contains((r1, k)));
                }
                if r2 != r {
                    assert(trusted.contains((r2, k)));
                }
            } else {
                assert(trusted.contains((r1, k2)));
                assert(trusted.contains((r2, k2)));
            }
        }
    }
}

/// A12: under the keyring invariant, two different attested reviewers were
/// vouched for by two different keys.
proof fn a12_distinct_signers(
    atts: Seq<Att>,
    trusted: Keyring,
    r1: u64,
    r2: u64,
    i: int,
    j: int,
)
    requires
        unique_owner(trusted),
        witnessed(atts, trusted, r1, i),
        witnessed(atts, trusted, r2, j),
        r1 != r2,
    ensures
        atts[i].key != atts[j].key,
{
    if atts[i].key == atts[j].key {
        assert(trusted.contains((r1, atts[i].key)));
        assert(trusted.contains((r2, atts[i].key)));
    }
}

/// Whether `x` is in `xs`, computed.
fn contains_exec(xs: &Vec<u64>, x: u64) -> (res: bool)
    ensures
        res == xs@.contains(x),
{
    let mut i: usize = 0;
    while i < xs.len()
        invariant
            0 <= i <= xs.len(),
            forall|k: int| 0 <= k < i ==> xs@[k] != x,
        decreases xs.len() - i,
    {
        if xs[i] == x {
            assert(xs@[i as int] == x);
            return true;
        }
        i = i + 1;
    }
    false
}

/// The evidence as the set of attested reviewer tokens.
spec fn as_set(att: Seq<u64>) -> ISet<u64> {
    ISet::new(|x: u64| att.contains(x))
}

/// A13: the executable attested gate computes exactly the spec gate.
fn check_approval_attested(
    require: bool,
    min: u64,
    required: &Vec<u64>,
    exclude_author: bool,
    require_attested: bool,
    approved: bool,
    rs: &Vec<u64>,
    author: u64,
    att: &Vec<u64>,
) -> (res: bool)
    ensures
        res == gate_a(
            require,
            min,
            required@,
            exclude_author,
            require_attested,
            approved,
            rs@,
            author,
            as_set(att@),
        ),
{
    let ghost s = as_set(att@);
    if !require {
        return true;
    }
    if !approved {
        return false;
    }
    let mut count: u64 = 0;
    let mut i: usize = 0;
    while i < rs.len()
        invariant
            0 <= i <= rs.len(),
            s == as_set(att@),
            count as nat == counted_a(
                rs@.subrange(0, i as int),
                author,
                exclude_author,
                require_attested,
                s,
            ).len(),
            count <= i,
        decreases rs.len() - i,
    {
        let x = rs[i];
        let ghost pre = rs@.subrange(0, i as int);
        let ghost post = rs@.subrange(0, i as int + 1);
        assert(post.drop_last() =~= pre);
        assert(post.last() == x);
        let ok = (!exclude_author || x != author) && (!require_attested || contains_exec(att, x));
        if ok {
            count = count + 1;
        }
        i = i + 1;
    }
    assert(rs@.subrange(0, rs.len() as int) =~= rs@);
    let need: u64 = if min == 0 {
        1
    } else {
        min
    };
    if count < need {
        return false;
    }
    let mut j: usize = 0;
    while j < required.len()
        invariant
            require,
            approved,
            0 <= j <= required.len(),
            s == as_set(att@),
            counted_a(rs@, author, exclude_author, require_attested, s).len() >= effective_min(
                min,
            ),
            forall|k: int|
                #![trigger required@[k]]
                0 <= k < j ==> rs@.contains(required@[k]) && eligible(
                    required@[k],
                    author,
                    exclude_author,
                ) && vouched(required@[k], require_attested, s),
        decreases required.len() - j,
    {
        let who = required[j];
        let found = contains_exec(rs, who);
        let vouch = !require_attested || contains_exec(att, who);
        if !found || (exclude_author && who == author) || !vouch {
            proof {
                if gate_a(
                    require,
                    min,
                    required@,
                    exclude_author,
                    require_attested,
                    approved,
                    rs@,
                    author,
                    s,
                ) {
                    assert(rs@.contains(required@[j as int]));
                    assert(vouched(required@[j as int], require_attested, s));
                }
            }
            return false;
        }
        assert(rs@.contains(required@[j as int]));
        assert(vouched(required@[j as int], require_attested, s));
        j = j + 1;
    }
    true
}

/// Non-vacuity: a concrete trusted, verifying attestation passes the gate.
proof fn a7_nonvacuous() {
    let rs = seq![7u64];
    let atts = seq![Att { reviewer: 7, key: 70, sig_ok: true }];
    let trusted = ISet::empty().insert((7u64, 70u64));
    assert(witnessed(atts, trusted, 7, 0));
    assert(rs[0] == 7);
    assert(rs.contains(7));
    let att = attested(atts, rs, trusted);
    assert(att.contains(7));
    assert(rs.drop_last() =~= Seq::<u64>::empty());
    assert(counted_a(rs.drop_last(), 0, true, true, att) == Seq::<u64>::empty());
    assert(rs.last() == 7);
    assert(eligible(7, 0, true) && vouched(7, true, att));
    assert(counted_a(rs, 0, true, true, att) == Seq::<u64>::empty().push(7));
    assert(counted_a(rs, 0, true, true, att).len() == 1);
    assert(gate_a(true, 1, Seq::empty(), true, true, true, rs, 0, att));
}

fn main() {
}

} // verus!
