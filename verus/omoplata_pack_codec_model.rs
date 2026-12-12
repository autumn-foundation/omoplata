// Machine-checked model of compressed pack entries (ADR-0027).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// ADR-0024 stored each object's envelope in a pack as is. ADR-0027 deflates
// it when that makes it strictly smaller, and the version-2 index records two
// lengths per entry: `len`, the bytes stored in the pack, and `raw`, the
// envelope's length. Stored-as-is entries have `len == raw`; deflated ones have
// `len < raw`. The codec itself (flate2's raw deflate) is untrusted: nothing
// here assumes it is correct, only that the reader checks what it returns.
// Proven here:
//
//   K7  index validity, v2: on top of K1's ordering and bounds, every entry
//       satisfies the codec bound `len <= raw <= len * MAX_RATIO + SLACK`, so
//       a corrupt index can never make a reader allocate more than a fixed
//       multiple of the bytes actually in the pack; the executable check
//       accepts exactly those indexes -> `validate_index_v2`, `k7_*`
//   K8  bounded inflation: the decoder writes into a buffer of exactly `raw`
//       bytes and accepts only a stream that ends there and consumes all its
//       input, so an accepted entry decodes to exactly `raw` bytes and no
//       entry ever yields more -> `decode_accepts`, `k8_*`
//   K9  read integrity: whatever the codec does, a packed read returns bytes
//       only if they hash to the key it was asked for; and when the codec
//       round-trips (the writer's encode is undone by decode), a read of what
//       the writer stored returns exactly the object's envelope -> `k9_*`
//   K10 the writer's choice: it keeps the deflated form only when strictly
//       shorter and within the codec bound, so every entry it emits meets K7
//       whatever the codec does -> `choose_form`, `k10_*`
//
// Keys are u64 under their total order (as in omoplata_pack_model.rs); byte
// strings are `Seq<u8>`; the hash is an uninterpreted spec function. No
// `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

/// Pack magic and trailing checksum bound the object region, as in K1.
pub const MAGIC: u64 = 8;
pub const SUM: u64 = 32;

/// Deflate's worst-case expansion is 1032:1 (a run of one byte repeated, 258
/// bytes per 2-bit-ish code). `SLACK` covers the end-of-block and header bits
/// of a stream too short for the ratio to dominate.
pub const MAX_RATIO: u64 = 1032;
pub const SLACK: u64 = 64;

// ===== K7: v2 index validity ===============================================

#[derive(Clone, Copy)]
pub struct Entry2 {
    pub key: u64,
    pub off: u64,
    /// Bytes stored in the pack.
    pub len: u64,
    /// Length of the object's envelope once decoded.
    pub raw: u64,
}

pub open spec fn entry_in_bounds(e: Entry2, pack_len: u64) -> bool {
    MAGIC <= e.off && e.off as int + e.len as int <= pack_len as int - SUM as int
}

/// The codec bound: never shorter than stored, never more than deflate could
/// expand to.
pub open spec fn codec_bound(e: Entry2) -> bool {
    e.len <= e.raw && e.raw as int <= e.len as int * MAX_RATIO as int + SLACK as int
}

pub open spec fn deflated(e: Entry2) -> bool {
    e.len < e.raw
}

pub open spec fn valid_index_v2(es: Seq<Entry2>, pack_len: u64) -> bool {
    &&& pack_len >= MAGIC + SUM
    &&& forall|i: int, j: int| 0 <= i < j < es.len() ==> #[trigger] es[i].key < #[trigger] es[j].key
    &&& forall|i: int| 0 <= i < es.len() ==> entry_in_bounds(#[trigger] es[i], pack_len)
    &&& forall|i: int| 0 <= i < es.len() ==> codec_bound(#[trigger] es[i])
}

/// The largest `len` for which `len * MAX_RATIO + SLACK` fits in a u64:
/// `(u64::MAX - SLACK) / MAX_RATIO`.
pub const LEN_LIMIT: u64 = 17874752009408480;

/// The executable codec check from `codec_bound` in pack.rs (which saturates
/// instead: a bound above u64::MAX admits every u64 `raw`).
pub fn check_codec(len: u64, raw: u64) -> (ok: bool)
    ensures
        ok == codec_bound(Entry2 { key: 0, off: 0, len, raw }),
{
    if raw < len {
        return false;
    }
    if len > LEN_LIMIT {
        assert(len as int * MAX_RATIO as int + SLACK as int > u64::MAX as int);
        return true;
    }
    assert(len as int * MAX_RATIO as int + SLACK as int <= u64::MAX as int);
    raw <= len * MAX_RATIO + SLACK
}

/// K7: `validate_index` in pack.rs for a v2 index, as a verified loop. A v1
/// index is the special case `raw == len` for every entry.
pub fn validate_index_v2(es: &Vec<Entry2>, pack_len: u64) -> (ok: bool)
    ensures
        ok == valid_index_v2(es@, pack_len),
{
    if pack_len < MAGIC + SUM {
        return false;
    }
    let hi = pack_len - SUM;
    let mut i: usize = 0;
    while i < es.len()
        invariant
            0 <= i <= es.len(),
            pack_len >= MAGIC + SUM,
            hi == pack_len - SUM,
            forall|a: int, b: int| 0 <= a < b < i ==> #[trigger] es@[a].key < #[trigger] es@[b].key,
            forall|a: int| 0 <= a < i ==> entry_in_bounds(#[trigger] es@[a], pack_len),
            forall|a: int| 0 <= a < i ==> codec_bound(#[trigger] es@[a]),
        decreases es.len() - i,
    {
        let e = es[i];
        if i > 0 && es[i - 1].key >= e.key {
            assert(!(es@[i - 1].key < es@[i as int].key));
            return false;
        }
        if e.off < MAGIC || e.off > hi || e.len > hi - e.off {
            assert(!entry_in_bounds(es@[i as int], pack_len));
            return false;
        }
        if !check_codec(e.len, e.raw) {
            assert(!codec_bound(es@[i as int]));
            return false;
        }
        assert forall|a: int, b: int| 0 <= a < b < i + 1 implies #[trigger] es@[a].key
            < #[trigger] es@[b].key by {
            if b == i && a < i - 1 {
                assert(es@[a].key < es@[i - 1].key);
            }
        }
        i = i + 1;
    }
    true
}

/// A v1 index (ADR-0024) read as v2, with `raw := len`, meets the codec bound
/// for every entry: old packs stay readable under the new check.
pub proof fn k7_v1_entries_meet_codec_bound(e: Entry2)
    requires
        e.raw == e.len,
    ensures
        codec_bound(e),
        !deflated(e),
{
}

/// K7's point: the decode buffer of any entry of a valid index is bounded by a
/// fixed multiple of the pack's size, whatever the index claims.
pub proof fn k7_decode_buffer_bounded_by_pack(es: Seq<Entry2>, pack_len: u64, i: int)
    requires
        valid_index_v2(es, pack_len),
        0 <= i < es.len(),
    ensures
        es[i].raw as int <= pack_len as int * MAX_RATIO as int + SLACK as int,
{
    let e = es[i];
    assert(entry_in_bounds(e, pack_len));
    assert(codec_bound(e));
    assert(e.len as int <= pack_len as int);
    assert(e.len as int * MAX_RATIO as int <= pack_len as int * MAX_RATIO as int) by (nonlinear_arith)
        requires
            e.len as int <= pack_len as int,
    ;
}

// ===== K8: bounded inflation ===============================================
//
// The shipping decoder (`inflate_exact` in pack.rs) hands flate2 an output
// buffer of exactly `raw` bytes and one call with `FlushDecompress::Finish`.
// The call reports how many input bytes it consumed, how many output bytes it
// produced (never more than the buffer), and whether the stream ended. The
// decoder accepts only `StreamEnd` with all input consumed and the buffer
// exactly full.

pub struct Inflated {
    pub consumed: u64,
    pub produced: u64,
    pub ended: bool,
}

/// What any inflater can report: it cannot consume more input than given nor
/// write past the buffer it was handed.
pub open spec fn plausible(r: Inflated, input_len: u64, raw: u64) -> bool {
    r.consumed <= input_len && r.produced <= raw
}

pub open spec fn accepted(r: Inflated, input_len: u64, raw: u64) -> bool {
    r.ended && r.consumed == input_len && r.produced == raw
}

/// The decoder's acceptance test, as in `inflate_exact`.
pub fn decode_accepts(r: &Inflated, input_len: u64, raw: u64) -> (ok: bool)
    ensures
        ok == accepted(*r, input_len, raw),
{
    r.ended && r.consumed == input_len && r.produced == raw
}

/// K8: an accepted entry decodes to exactly `raw` bytes, and no outcome,
/// accepted or not, yields more than `raw` bytes.
pub proof fn k8_accepted_is_exact(r: Inflated, input_len: u64, raw: u64)
    requires
        plausible(r, input_len, raw),
    ensures
        r.produced <= raw,
        accepted(r, input_len, raw) ==> r.produced == raw,
{
}

/// K8: a stream with trailing bytes it did not consume, or one that ended
/// short, or one that did not end within the buffer, is refused.
pub proof fn k8_partial_streams_refused(r: Inflated, input_len: u64, raw: u64)
    requires
        plausible(r, input_len, raw),
        r.consumed < input_len || r.produced < raw || !r.ended,
    ensures
        !accepted(r, input_len, raw),
{
}

// ===== K9: read integrity ==================================================

/// The object hash (SHA-256 of the envelope), uninterpreted.
pub uninterp spec fn hash(b: Seq<u8>) -> u64;

/// The codec, uninterpreted: `encode` is the writer's deflate, `decode` the
/// reader's inflate; `decode` may fail.
pub uninterp spec fn encode(b: Seq<u8>) -> Seq<u8>;

pub uninterp spec fn decode(stored: Seq<u8>, raw: nat) -> Option<Seq<u8>>;

/// What the reader returns for an entry: the stored bytes if not deflated,
/// else their decoding; then the digest check of `read_object`.
pub open spec fn read_entry(key: u64, stored: Seq<u8>, raw: nat) -> Option<Seq<u8>> {
    let body = if stored.len() == raw {
        Some(stored)
    } else {
        decode(stored, raw)
    };
    match body {
        Some(b) => if hash(b) == key {
            Some(b)
        } else {
            None
        },
        None => None,
    }
}

/// K9 soundness: whatever the stored bytes and whatever the codec returns, a
/// read that yields bytes yields bytes that hash to the key.
pub proof fn k9_read_is_sound(key: u64, stored: Seq<u8>, raw: nat)
    ensures
        match read_entry(key, stored, raw) {
            Some(b) => hash(b) == key,
            None => true,
        },
{
}

/// What the writer stores for envelope `env` (`chosen_len` below is the same
/// rule on lengths): the deflated form when strictly shorter and within the
/// codec bound, else `env` itself.
pub open spec fn use_deflated(env: Seq<u8>) -> bool {
    encode(env).len() < env.len() && env.len() <= encode(env).len() * MAX_RATIO as int
        + SLACK as int
}

pub open spec fn stored_form(env: Seq<u8>) -> Seq<u8> {
    if use_deflated(env) {
        encode(env)
    } else {
        env
    }
}

/// K9 completeness: if the codec round-trips this envelope, a read of what the
/// writer stored returns exactly the envelope.
pub proof fn k9_round_trip(env: Seq<u8>)
    requires
        use_deflated(env) ==> decode(encode(env), env.len()) == Some(env),
    ensures
        read_entry(hash(env), stored_form(env), env.len()) == Some(env),
{
}

// ===== K10: the writer's choice ============================================

/// The stored length the writer picks for an envelope of `raw` bytes whose
/// deflated form is `deflated_len` bytes: the deflated form only when it is
/// strictly shorter and meets the codec bound, else the envelope as is.
pub open spec fn chosen_len(raw: u64, deflated_len: u64) -> u64 {
    if deflated_len < raw && codec_bound(Entry2 { key: 0, off: 0, len: deflated_len, raw }) {
        deflated_len
    } else {
        raw
    }
}

/// `PackWriter::add`'s choice, as in pack.rs.
pub fn choose_form(raw: u64, deflated_len: u64) -> (len: u64)
    ensures
        len == chosen_len(raw, deflated_len),
        len <= raw,
{
    if deflated_len < raw && check_codec(deflated_len, raw) {
        deflated_len
    } else {
        raw
    }
}

/// K10: every entry the writer emits meets K7's codec bound, whatever the
/// codec produced: a deflated form that would break the bound (no real
/// deflate stream does) is simply not used.
pub proof fn k10_writer_meets_codec_bound(raw: u64, deflated_len: u64, key: u64, off: u64)
    ensures
        codec_bound(Entry2 { key, off, len: chosen_len(raw, deflated_len), raw }),
{
    if chosen_len(raw, deflated_len) == raw {
        assert(raw as int <= raw as int * MAX_RATIO as int + SLACK as int) by (nonlinear_arith);
    }
}

/// K10: a deflated entry is strictly shorter than its envelope, so stored and
/// deflated entries are told apart by `len < raw` alone (the reader's rule).
pub proof fn k10_deflated_iff_shorter(raw: u64, deflated_len: u64)
    ensures
        (chosen_len(raw, deflated_len) < raw) == (deflated_len < raw && codec_bound(
            Entry2 { key: 0, off: 0, len: deflated_len, raw },
        )),
{
}

fn main() {
}

} // verus!
