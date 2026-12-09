# ADR-0025: The landing runner lands contiguous entries in one batch

**Status:** accepted. Closes the "Tier-0 batching of contiguous disjoint
entries through the runner" future work of
[ADR-0020](0020-persistent-landing-queue.md), reusing the batch landing of
[ADR-0009](0009-named-landing-queues.md) and
[ADR-0016](0016-line-disjoint-batch-landing.md).

## Context

ADR-0020 gave the repository one landing runner that drains
`.omoplata/landing-queue.json` oldest first. It lands **one entry at a time**:
every entry pays a full `land_core` (approval, materialization, the P9
validator, reconciliation into `reconciled/<queue>`, one op-log transaction).
When a fleet of agents finishes work together, the queue grows faster than
the runner drains it, and the validator, usually the slowest step, runs once
per entry.

`omo land a b c` already lands several submissions in one transaction: it
gates them together, reconciles them against the queue's pre-land base in one
fold, runs the validator once over all of them, and advances
`reconciled/<queue>` once. The runner just never used it.

Two things make batching through a queue harder than a direct batch:

- **Order.** The queue promises arrival order (Q3). A batch must not let a
  younger entry land ahead of an older one it skipped.
- **Blame.** A direct `omo land a b c` that is refused refuses all three. In a
  queue, one bad submission must not take its neighbours down with it
  (ADR-0020 rejected "stop the line" for the same reason).

## Decision

### 1. `omo queue run --batch N`

`omo queue run` takes `--batch N` (default 1, which is ADR-0020's runner
unchanged). With `N > 1` each turn of the runner takes a **batch**:

`LandingQueue::batch(filter, N)` is the head (Q3) followed by the entries
right behind it in the filtered landing order, for as long as they target the
head's queue, at most `N` in all. With no `--queue` filter the batch stops at
the first entry of another queue, so `trunk #3` never lands ahead of an older
`release #2`. With `--queue Q` only `Q`'s entries are in the order, so the
batch runs across entries of other queues it is not draining.

### 2. Trim to what can share one landing

Before landing, the runner cuts the batch before the first entry that

- names a submission that does not load (it is refused on its own turn, as
  before);
- is **already landed at its tip** (ADR-0020 §4 crash recovery records it on
  its own turn without landing it again); or
- shares a change with an earlier entry of the batch (landing one change twice
  in one fold is not what landing it twice in a row does).

What remains, if it has two or more entries, goes to `land_core` as one call,
exactly the call `omo land a b c` makes. So a batch passes every gate a direct
batch landing passes: each submission's approval and attestation, the
validator (once, over the whole batch's content), the strict queue's
carried-conflict rule after reconciling the whole batch, and one locked op-log
transaction that lands every change and advances `reconciled/<queue>` once.

### 3. Bisect a refused batch down to its head

If the queue refuses the batch, the runner does **not** record a refusal. It
retries the first half (`n / 2` entries), and halves again on each refusal,
down to the head alone, which takes ADR-0020's one-entry path. Whatever lands
is a prefix of the batch; whatever the attempt did not include stays pending
and is batched again on the next turn.

So **an entry is only ever refused by an attempt that held it alone**, at its
turn, after every older entry has its verdict, through the same one-entry path
ADR-0020's runner uses. A batch is never refused as a whole. A refused batch only
costs time (at most `log2 N` extra attempts before the head lands alone, each
of which may run the validator). A failed attempt writes no ref and no op-log
entry; it may leave the merged tree it computed in the object store and the
auto-snapshots of the batch's workspaces in the op log, which the entries'
own turns would have written anyway.

### 4. Outcomes

Every entry still gets its own outcome, recorded together under one lock. A
landed outcome carries `batch`, the size of the landing that took it:

```console
$ omo queue run --batch 8
#0  trunk  sub-a  landed in a batch of 3: Submission sub-a landed in queue trunk
#1  trunk  sub-b  landed in a batch of 3: Submission sub-b landed in queue trunk
#2  trunk  sub-c  landed in a batch of 3: Submission sub-c landed in queue trunk
```

In `--json` and in `landing-queue.json` the field is written only when it is
above 1, and a file without it reads as 1, so old and new runners share a
queue file. Exit codes are unchanged (0 / 3 / 1 / 2).

### 5. Machine-checked model (D1-D6)

`verus/omoplata_landing_queue_model.rs` extends the Q1-Q6 model:

- **D1** a batch is empty exactly when no entry matches the filter, and its
  first member is the head;
- **D2** a batch is a prefix of the filtered order: a matching entry older
  than a member is a member (no overtaking);
- **D3** every member targets the head's queue;
- **D4** a batch holds at most `max(1, N)` entries and is maximal: a shorter
  one ended at the queue's end or at a matching entry of another queue;
- **D5** every non-empty prefix of a batch satisfies D1-D3 (so trimming and
  bisection keep FIFO), and completing a prefix keeps the queue well-formed
  and strictly shrinks it (a batched drain terminates);
- **D6** bisection ends in an admitted batch of 2..=n entries or in the head
  alone, the only attempt that can record a refusal.

`batch_exec` is the executable selection, proved to compute a batch with
D1-D4. A proptest in `landing_tests.rs` checks D1-D5 against the shipping
`LandingQueue::batch` over arbitrary operation sequences, and CLI tests in
`tests/landing_queue.rs` cover a clean batch, a refused batch bisected around
its bad entry, a batch stopping at another queue, and a batch stopping before
an already-landed entry.

## Options considered

**Batch by default.** Rejected for now. With a validator, a batched landing
runs the validator once over every submission's content at once (the same
layout `omo land a b c` gives it), which a validator written for one
submission may not expect, and a refused batch runs it again on each half.
Opt-in keeps ADR-0020's behaviour for existing runners.

**Bisect both halves.** Classic bisection would also try the second half of a
refused batch. Rejected: landing the second half before the first half has a
verdict would overtake older entries (D2). Halving prefixes keeps order; the
second half simply forms the next turn's batch.

**Pre-check disjointness and batch only disjoint entries.** Rejected as the
gate. Reconciliation is already the authority on content (ADR-0016 §4): it
merges line-disjoint edits and carries incompatible ones as values on a
permissive queue, which is what landing them one by one does too. A
definition-support pre-check would refuse batches the queue would accept.

**Record a refused batch as refusing all its entries.** Rejected: one bad
submission would refuse its neighbours, the failure mode ADR-0020 avoids.

## Consequences

- A fleet's queue drains in a fraction of the landings: N disjoint entries
  cost one approval pass, one materialization, one validator run and one
  op-log transaction instead of N.
- Refusals stay individual: an entry is refused only when landing it alone,
  at its turn, is refused.
- A refused batch costs extra attempts. A queue that refuses often should run
  with a small `--batch` or none.
- `omo push` and `omo serve` still land synchronously; enqueueing a pushed
  submission on the remote remains future work (ADR-0020).
