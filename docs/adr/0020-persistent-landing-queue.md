# ADR-0020: A persistent landing queue with a single runner

**Status:** accepted. Implements the first step of
[ADR-0008](0008-multi-writer-concurrency.md) Option C (the single-writer
landing daemon) and the `queued()` revset named in the design doc §5.8/§5.10
and in the README's "still reduced" list.

## Context

`omo land` is synchronous: the caller applies the queue's policy, reconciles,
and lands in one command, serialized with everyone else on the repository
`flock`. That is safe (ADR-0008) but it is not a queue:

- there is no **standing membership**. An agent that finishes work has to
  land it itself, at that moment, and retry if the gate refuses;
- nothing can **answer "what is waiting"**, so there is no `queued()` revset
  and no way to compose it with `landed()` (for example, "on the release line
  and still waiting for trunk");
- every landing runs in whatever process the author happens to be, so the
  order of landings is whoever wins the lock, not the order work arrived.

ADR-0008 named the destination: one long-lived process that owns landing,
with the per-command lock becoming its internal invariant. That ADR also
warned that a socket, IPC, and process-lifecycle surface was out of
proportion to the need. This ADR takes the part of Option C that delivers
the value (one ordered queue, one runner) and leaves the IPC out.

## Decision

### 1. Queue membership is a file, mutated under the repository lock

`.omoplata/landing-queue.json` holds a `LandingQueue`
(`omoplata-work/src/landing.rs`):

| Field | Meaning |
|-------|---------|
| `next_seq` | the `EntrySeq` the next enqueue receives; only grows |
| `pending` | waiting `(seq, submission, queue)` entries, strictly increasing by seq |
| `processed` | the last 200 outcomes (`landed` with message and carried count, or `refused` with the reason) |

Every mutation goes through `LandingQueue::mutate_locked`, the same
`load → mutate → save` under `repo.lock()` with `atomic_write` that the op
log, queue registry and workspace registry use. A loaded file that breaks the
ordering or uniqueness invariants is refused (`WorkError::Decode`) rather
than trusted.

A submission may wait in a queue at most once (`WorkError::AlreadyQueued`);
it may wait in several different queues at once, which is the backport story
of ADR-0009 expressed as membership.

### 2. Enqueue checks existence; the gates run at the runner

`omo queue enqueue <id...> [--queue Q]` refuses an unknown queue or an
unrecorded submission, and nothing else. Approval, validation and the
carried-conflict rule are evaluated **when the runner reaches the entry**,
against the queue's landed state at that moment, which is the state the
landing will actually be made on. Gating at enqueue time would check against
a base that may have moved by the time the entry lands.

`omo queue dequeue <id> [--queue Q]` withdraws a waiting entry.
`omo queue pending [--queue Q] [--history] [--json]` lists entries in landing
order, and with `--history` the recent outcomes.

### 3. One runner, enforced by a second lock

`omo queue run [--queue Q] [--watch] [--interval-ms N] [--json]` first takes
`.omoplata/landing-runner.lock` with a non-blocking `flock`
(`Repository::try_lock_runner`). A second runner exits 2 with "another
landing runner is already draining". As with the repository lock, the kernel
releases it if the runner dies, so there is no stale-runner bookkeeping.

The runner lock is separate from the repository lock on purpose. The runner
holds it for its whole life, while each landing still takes the repository
lock only for its own critical section. Enqueues, `omo queue pending`,
revsets, and even a direct `omo land` keep working while a runner is up.

The runner loop:

1. load the queue and take the **head**: the oldest pending entry the
   `--queue` filter selects;
2. land it through `land_core`, the same function `omo land` calls, so a
   queued landing passes exactly the gates a direct landing does (approval
   and attestation, P9 validation, strict carried-conflict rule,
   reconciliation into `reconciled/<queue>`);
3. record the outcome with `complete(seq, outcome)` under the lock, and print
   it (one JSON line each with `--json`);
4. repeat. A refusal is recorded and the runner **moves on**, so one bad
   submission does not block the line behind it.

Without `--watch` the runner drains and exits: 0 if everything landed clean,
3 if it landed but a queue head carries conflict values, 1 if any entry was
refused (the ADR-0011 codes). With `--watch` it polls until interrupted.

### 4. Crash recovery without double landing

A runner can die after `land_core` committed the landing but before the
outcome was recorded. The entry is then still pending. Before landing an
entry, the runner checks `is_landed_at_tip`: every change of the submission
has a tip and the queue's public ref for it already points at that tip, and
no workspace of those changes has edits that are not yet snapshotted (those
go through `land_core`, which snapshots them, as `omo land` would). If so the
entry is recorded as landed, with the conflict values the queue's
reconciled head carries now, and nothing is written to the op log.

### 5. `queued(<queue>)` revset

`RevExpr::Queued` and `RevsetContext::queued` add `queued(<queue>)`, bare
`queued()` meaning `trunk` as `landed()` does. It evaluates to the current
tips of every change of every submission waiting in that queue
(`queued_tips`). Typical queries:

- `queued()`: what is waiting to land on trunk;
- `queued() & landed(release-1.2)`: already on the release line, still
  waiting for trunk;
- `queued(release-1.2) & ~landed(trunk)`: being backported before it reached
  trunk.

### 6. Machine-checked model (Q1-Q6)

`verus/omoplata_landing_queue_model.rs` models the queue as a counter, the
pending sequence, and the set of retired seqs:

- **Q1** enqueue, complete and dequeue keep pending seqs strictly increasing
  and below the counter;
- **Q2** a submission waits in a given queue at most once;
- **Q3** the head is the oldest entry the filter selects (FIFO);
- **Q4** a retired seq is never pending again;
- **Q5** a matching entry implies a head, and completing it shrinks the
  queue, so a drain terminates;
- **Q6** the executable head search computes exactly the spec head.

A proptest in `landing_tests.rs` replays arbitrary operation sequences
against the shipping type and checks the same invariants.

## Options considered

**A socket daemon that owns the op log (ADR-0008 Option C as written).**
Strongest isolation, but it needs an IPC protocol, a client fallback when
the daemon is down, and lifecycle management. Every benefit this ADR is
after (ordering, membership, one runner, a queryable queue) comes from the
queue file plus the runner lock. `omo serve` already exists for the
networked case. Deferred, not rejected.

**Gate at enqueue time.** Rejected: the queue's landed state moves between
enqueue and landing, so an enqueue-time verdict can be stale in both
directions. Landing re-checks anyway.

**Stop the line on a refusal.** Rejected as the default. A merge queue that
stalls on the first bad entry turns one failing submission into a blocked
fleet. The refusal is recorded with its reason in `--history` and the exit
code, and the author re-enqueues after fixing it.

**Hold the repository lock for the runner's life.** Rejected: `flock` locks
are per open file description, so `land_core`'s own `repo.lock()` would
block against the runner. It would also stop enqueues while the runner is
idle.

## Consequences

- Agents can hand work to the queue and walk away. Landing order is arrival
  order per queue, and `queued()` makes the queue visible to revsets.
- Single-command `omo land` is unchanged and still available, including
  while a runner is up; it simply does not wait its turn. A shop that wants
  strict ordering runs only the runner.
- An entry withdrawn while the runner is landing it still lands; the runner
  reports that its outcome could not be recorded. The window is one
  landing.
- The queue lands **one entry at a time**. Tier-0 batching of contiguous
  entries through the runner shipped as `--batch N` in
  [ADR-0025](0025-batched-queue-runner.md).
- Polling, not notification: a `--watch` runner notices new entries within
  `--interval-ms`. Good enough at CLI scale.
- `omo push` and `omo serve` still land synchronously on the authority;
  enqueueing a pushed submission on the remote is future work.
