# ADR-0026: A push can join the remote's landing queue

**Status:** accepted. Closes the "enqueueing a pushed submission on the
remote" future work of [ADR-0020](0020-persistent-landing-queue.md) and
[ADR-0025](0025-batched-queue-runner.md), over both transports of
[ADR-0010](0010-distributed-omoplata.md) and the forge library of
[ADR-0017](0017-hosted-remotes.md).

## Context

ADR-0020 gave a repository a persistent landing queue and one runner that
drains it in arrival order; ADR-0025 let the runner land contiguous entries
together. Both only helped work that was already in the authority's
repository. A fleet of agents that each work in their own clone and hand
results to a shared authority still went through `omo push`, which lands
synchronously: every push paid a full landing (approval, materialization,
the P9 validator, reconciliation) while holding the client's connection,
pushes landed in whatever order they reached the lock, and none of them
could share a batched landing. The queue and the runner sat idle for the
very workload they were built for.

Putting a push into the queue raises one question a local enqueue does not.
A queued entry lands the *current* tips of its changes when the runner
reaches it (ADR-0020). In a local repository that is the author's own
business. On a shared authority, anyone with push access could move a change
of someone else's waiting entry, or re-push their own with different content,
after the pusher had been told "queued". The pusher must be able to rely on
**what the runner lands is what was queued**.

## Decision

### 1. `omo push --enqueue`, `POST /enqueue`

`omo push <remote> <id> --enqueue [--queue Q]` replicates the submission's
object closure exactly as `omo push` does, then asks the remote to queue it
instead of landing it. Over HTTP this is a new route, `POST /enqueue`, with
the `/push` payload. A server that predates this ADR answers 404, and the
client reports that rather than falling back: a push that asked to queue is
never landed by mistake.

On the authority (`enqueue_pushed`, shared by the local-path transport,
`omo serve` and `sync::respond`):

1. `require_own_refs`: the tips name only the submission's own changes, none
   in a reserved namespace (unchanged from ADR-0018).
2. The queue's **approval gate** runs now, against the authority's keyring and
   the pushed tips. A push its queue would refuse for want of review fails
   at the door instead of waiting its turn to be refused. The remaining gates
   (carried values, the validator, reconciliation, batch disjointness) are
   the runner's, at the entry's turn, so they judge the trunk the entry
   actually lands on.
3. Under **one hold of the repository lock**: the admission check (§2), then
   store the submission record, move the pushed changes' refs, and append the
   entry to the queue. The queue file is written after the op log, so a crash
   in between leaves the refs moved and the entry missing, and pushing again
   completes it (§2 makes the retry safe).

The reply names the entry: `queued in trunk as #4 (position 2)`.

### 2. Waiting work is frozen: `admit_push`

`omoplata_work::admit_push` decides every push against the authority's queue,
queued or synchronous:

- **W1.** A push may not move the tip of a change that belongs to any
  submission waiting in any queue. Refused, naming the waiting entry.
- **W6.** A push may not replace the stored record of a waiting submission
  with a different one (a new title, change list or approval set). Refused.
- **W2.** Re-pushing a submission already waiting in that queue, unchanged
  and at the same tips, changes nothing and reports the existing entry, so a
  client that lost the reply can simply retry.
- Otherwise the push is admitted (W3-W5): only the pushed changes' refs move,
  the queue stays well formed (Q1/Q2), and the entry waits at the pushed
  tips under the pushed record.

To change waiting work, withdraw it first: `omo queue dequeue <id> --remote
<r>` (`POST /dequeue`), then push again. The synchronous `omo push` obeys the
same freeze, so the only ways to move a waiting change are on the authority
itself (an author's local snapshot there, or `omo land`), which ADR-0020
already leaves to whoever runs the authority.

### 3. Seeing the remote queue

`GET /queue` serves the authority's `landing-queue.json`. `omo queue pending
--remote <r> [--history] [--json]` prints it exactly as the local command
does, so an agent can push, walk away, and later find its outcome in the
remote's history.

### 4. Proof

`verus/omoplata_push_queue_model.rs` models the authority as change refs,
stored records and the landing queue, and `admit_push` plus the locked
transaction as one step. It proves, with no `assume`, `admit` or
`external_body`:

| | Property | Theorem |
|---|---|---|
| W1 | no push moves a change of a waiting submission | `w1_pending_tips_frozen` |
| W2 | a refused push and an identical retry change nothing | `w2_not_enqueued_is_noop` |
| W3 | an admitted push moves only the pushed changes' refs | `w3_only_pushed_refs_move` |
| W4 | the queue stays well formed (Q1, Q2) and every waiting submission has a record | `w4_step_preserves_wf` |
| W5 | an admitted push waits in its queue, at its pushed tips, under its pushed record | `w5_admitted_push_is_queued` |
| W6 | no push changes a waiting submission's stored record | `w6_pending_records_stable` |

Dropping the frozen-tip check from `decide` makes W1 and W5 fail. The shipping
code is guarded by unit tests in `push_admission.rs` and by
`crates/omoplata-cli/tests/push_enqueue.rs`, which runs each scenario over a
local path and over HTTP through a stand-in forge.

## Alternatives considered

**Let a re-push update a waiting entry in place.** A merge queue that keeps
its place while its content changes lands content nobody saw queued, and on
an `--attested` queue would only fail later, at the runner. Rejected; withdraw
and re-push is explicit and costs one round trip.

**Run every gate at enqueue time.** The validator and reconciliation would
judge the trunk as it is now, not as it will be when the entry lands, and
would make the push as slow as a synchronous one. Only approval, which does
not depend on the trunk, is checked early.

**A flag on `/push` instead of a new route.** An older server ignores an
unknown JSON field and would land the push synchronously. A new route fails
closed.

**Freeze only queued pushes, not synchronous ones.** Then a synchronous push
of a shared change could move a waiting entry under its pusher. Rejected.

## Consequences

- A fleet can hand work to one authority and walk away; the authority's
  `omo queue run --watch --batch N` lands it in arrival order, batched, and
  `omo queue pending --remote` reports outcomes.
- A synchronous push that touches a change waiting in the queue is now
  refused. Before, it moved the change under the waiting entry.
- A synchronous push of a submission already waiting, unchanged and at the
  same tips, lands it now, like `omo land` beside a runner (ADR-0020); the
  runner then finds it landed at its tip and records it without landing it
  twice.
- Approval is checked twice for queued pushes (at the door and at the
  runner); the second check is the one that counts, so a keyring change in
  between takes effect.
- Anyone who can push can also withdraw a waiting entry over `/dequeue`, the
  same trust the bearer token already grants for landing.
- Still future work: notifying the runner instead of polling (ADR-0008
  Option C's IPC), and per-pusher authorization on a shared token.
