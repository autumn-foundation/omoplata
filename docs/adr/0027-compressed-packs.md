# ADR-0027: Compressed pack entries

**Status:** accepted. Amends [ADR-0024](0024-packed-object-store.md): packs
written from now on deflate each object that shrinks, behind a version-2
index; version-1 packs stay readable and `omo repack` rewrites them.

## Context

ADR-0024 moved batches of objects into packs to cut file counts, and left
compression out on purpose: the win it measured came from fewer `open`s, not
fewer bytes. It named compression as the next step "if repository sizes make
that matter", behind a new index version.

They do. `omo git import` of this repository stores 1,235 objects in 14.1 MiB
of envelopes, and every workspace snapshot, fetch and push adds more. Source
text deflates well; nothing in the store took advantage of it.

## Decision

### Format

The pack file is unchanged (`OMOPACK1 | entries | sha256`). The index gains a
column:

```text
pack-<hex>.idx  "OMOIDX02" | alg u8 | digest_len u8 | 6 zero bytes
                | count u64 | pack_len u64 | pack checksum (32)
                | count x (digest | offset u64 | len u64 | raw u64)
                | sha256(all before)
```

`len` is what the entry takes in the pack, `raw` is the length of the envelope
it decodes to. **`len == raw` means stored as is; `len < raw` means raw
deflate** (RFC 1951, no zlib header: the object digest is the checksum). There
is no flag byte: the writer keeps the deflated form only when it is strictly
shorter, so the two cases never overlap.

A version-1 index (`OMOIDX01`) is read as before, as if `raw == len` for every
entry.

### Validation (K7)

On top of ADR-0024's checks (K1), every entry must satisfy the **codec bound**
`len <= raw <= len * 1032 + 64`. 1032:1 is deflate's worst-case expansion, so
no real stream breaks it, and it means a corrupt index can never make a reader
allocate more than a fixed multiple of the bytes actually in the pack. An entry
outside it makes the index `CorruptPack` (`Codec`), like any other K1 failure.

### Reading (K8, K9)

`inflate_exact` hands the decoder a buffer of exactly `raw` bytes, never grown,
and accepts the result only if the stream ended there and consumed every stored
byte. A stream that ends short, runs long, or has trailing bytes is
`CorruptPack` (`Inflate`). The decoded envelope then goes through the same
digest check as a loose read, so whatever the codec does, a read returns bytes
only if they hash to the id asked for.

### Writing (K10) and levels

`PackWriter::add` deflates each envelope of 32 bytes or more and keeps the
result only if it is strictly shorter and within the codec bound; otherwise it
stores the envelope. Hashes, tree entries and other high-entropy objects are
therefore stored as is, at the cost of one failed compression attempt.

- **Batches and their roll-ups** (snapshots, imports, fetches, pushes) deflate
  at level 1: they are on every command's hot path.
- **An explicit `omo repack`** deflates at level 6: it is maintenance a user
  runs and waits for. It also rewrites a lone version-1 pack, which is the
  migration (no other step is needed; old packs read fine until then).
- `omo repack` now prints the stored and uncompressed sizes of the packs.
- `omo repack --loose` still writes plain loose files: the downgrade path to
  an `omo` from before this ADR, as it was for ADR-0024.

The codec is `flate2` on its `zlib-rs` backend (pure Rust, no C toolchain for
the musl and Windows edge builds), shared with `omoplata-git`'s inflate of git
objects.

## What is proven

`verus/omoplata_pack_codec_model.rs` (22 verified, no `assume`/`admit`/
`external_body`):

| | Property | Theorems |
|---|---|---|
| K7 | the executable v2 index check accepts exactly the sorted, in-bounds indexes whose entries meet the codec bound; v1 entries meet it; every decode buffer is bounded by `pack_len * 1032 + 64` | `check_codec`, `validate_index_v2`, `k7_*` |
| K8 | the decoder accepts only a stream that ends exactly at `raw` with all input consumed, and no outcome yields more than `raw` bytes | `decode_accepts`, `k8_*` |
| K9 | a packed read returns bytes only if they hash to the key, whatever the codec does; if the codec round-trips, a read of what the writer stored returns exactly the envelope | `k9_*` |
| K10 | the writer's choice always meets the codec bound, and a stored entry is deflated iff it is shorter | `choose_form`, `k10_*` |

The codec is uninterpreted in the model: nothing assumes deflate is correct,
only that the reader checks it. Dropping the codec check from the validation
loop breaks verification. The shipping `codec_bound`, `inflate_exact` and the
writer's choice follow the model; the property test
`deflate_then_inflate_is_identity` round-trips arbitrary inputs,
`inflate_refuses_wrong_lengths_and_trailing_bytes` and
`corrupt_deflated_entry_is_an_error_not_wrong_bytes` (every byte of a deflated
entry flipped in turn) cover K8/K9, and the store's differential property test
now mixes compressible objects into every sequence of writes, batches,
repacks and unpacks.

## Consequences

Measured on this repository's own history (`omo git import`, 1,235 objects,
14.1 MiB of envelopes) and `bench/workload.sh` (11 runs, median, two
alternating rounds per binary on the same cloud box; noise is about ±10%):

| | Before | After |
|---|---|---|
| objects directory after `git import` | 14.1 MiB | 6.3 MiB (−56%) |
| after `omo repack` (level 6) | 14.1 MiB | 4.3 MiB (−69%), 0.26 s |
| `git-import` wall time | 224–240 ms | 262–293 ms (+17–25%) |
| `workspace-submit-land`, `hash`, `defs`, `track`, `merge-file`, `dup` | | within noise |

- Imports pay for the deflate on one core. The store shrinks by more than half
  for it; batches could compress on worker threads if imports become the
  bottleneck.
- An `omo` from before this ADR refuses a version-2 index as a corrupt pack
  rather than ignoring it. Downgrading takes `omo repack --loose` first, as
  downgrading past ADR-0024 already did.
- `omo repack` leaves a single current pack alone, so a store written only by
  batches stays at level 1 until a loose write or a second pack gives the next
  repack something to fold.
- Packs are still not deltified, and unreachable objects are still never
  collected.
