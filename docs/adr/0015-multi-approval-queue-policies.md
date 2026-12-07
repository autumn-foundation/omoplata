# ADR-0015: Multi-approval thresholds and named-reviewer queue policies

**Status:** accepted. Closes the "multi-approval thresholds and named-reviewer
policies" future work of [ADR-0009](0009-named-landing-queues.md).

## Context

ADR-0009 gave every landing queue a policy, but its approval rule was one bit:
`require_approval`. A submission was approved or not, and `Approval::Approved`
held a single reviewer; a second `omo approve` overwrote the first. That is
enough for trunk, but not for a release line, where a shop wants "two people
signed off" or "security looked at it". It also let an agent approve its own
submission and land it into any queue that required approval.

ADR-0009 deferred this to the bi-temporal approval model (§5.6). That model is
about *when* an approval was believed, which matters for audit; it is not needed
to count approvals at land time. The gate can ship now on the current
`Submission` record and move onto the bi-temporal model later unchanged.

## Decision

### 1. Approvals accumulate, one per person

`Approval::Approved` keeps its `reviewer` (the first approver) and gains
`co_reviewers`, every later approver in arrival order. `Submission::approve`
records a reviewer **at most once**: approving twice is the same as approving
once, and it returns whether the approval was new. `Submission::reviewers()`
lists them all. `co_reviewers` is omitted from the JSON when empty and defaults
to empty when absent, so submissions written before this ADR load unchanged and
single-approval submissions serialize exactly as before.
`reviewers()` also deduplicates, because a submission read from disk or
received by a remote authority never went through `approve` and may repeat a
name; every count is over that list. `omo approve` holds the repository lock
across load, approve and save, so concurrent reviewers never overwrite each
other's approvals.

`omo approve <id> --by NAME` reports the running tally:
`approved sub-1 (by bob; 2 approvals: alice, bob)`, or `already approved …`
when `NAME` had approved before.

### 2. Queue policy: threshold, named reviewers, author exclusion

`QueuePolicy` gains three fields, each defaulting to the old behaviour and
omitted from `queues.json` at its default:

| Field | Flag on `omo queue add` | Meaning |
|-------|-------------------------|---------|
| `min_approvals` (default 1) | `--min-approvals N` (N ≥ 1) | at least N distinct eligible reviewers |
| `required_reviewers` | `--reviewer NAME` (repeatable) | each named reviewer must be among the approvers; their approval counts toward N |
| `exclude_author` | `--exclude-author` | the submission author's approval is recorded but never counts, and can't satisfy a `--reviewer` naming the author |

`--no-approval` conflicts with all three. `omo queue list` shows the policy as
`approval=required` for the default and, for example,
`approval=2 incl:sec-lead not-author` otherwise.

### 3. One gate, every landing path

`QueuePolicy::check_approval(&Submission)` is the only approval check. It
returns the first unmet requirement as an `ApprovalShortfall` (no approval,
too few approvals, missing named reviewers). `land_submission_in_queue` and
`land_batch_in_queue` call it through `QueuePolicy::require_approved`, and the
CLI calls it before paying for materialization in `omo land`, in batch land
and in `land_pushed` (the authority side of `omo push`). `omo backport` lands
through `land_submission_in_queue`, so a backport into a stricter queue must
meet *that* queue's threshold.

A submission nobody approved keeps the old error
(`submission X is not approved (queue Q)`, `WorkError::SubmissionNotApproved`).
One that is approved but short of the policy gets
`WorkError::ApprovalPolicyUnmet`: `submission X is not approved enough for
queue Q: it has 1 of 2 required approvals`, or `… it still needs approval from
sec-lead`. Both exit 2, like every refused landing (ADR-0011).

### 4. Verified twin

`verus/omoplata_approval_model.rs` models `approve` and the gate over opaque
reviewer tokens and proves, with no `assume`/`admit`/`external_body`:

- **A1** `approve` keeps the reviewer list duplicate-free and is idempotent.
- **A2** a passing gate with threshold N means at least N distinct, recorded,
  eligible reviewers, none of them the author when the author is excluded.
- **A3** another approval never turns a pass into a refusal.
- **A4** the default policy is exactly the old rule, "approved by somebody".
- **A5** with author exclusion, the author approving alone never passes.
- **A6** the executable `check_approval` computes exactly the spec gate.

The shipping gate is guarded by unit tests and proptests
(`another_approval_is_monotone`, `verdict_counts_distinct_eligible_people`) in
`crates/omoplata-work/src/queue.rs`, submission tests in
`crates/omoplata-identity/src/submission.rs`, and CLI tests in
`crates/omoplata-cli/tests/approvals.rs` (land, batch, push and backport).

## Consequences

- Release queues can require two-person review and named sign-off, and can stop
  an agent from approving its own work, with no change for repositories that
  don't opt in.
- `omo approve` now adds to the approval instead of replacing it. A script that
  relied on a second `approve` replacing the first reviewer will see both
  names. `ApprovalCertificate::approved_by` on a backport still names the
  first reviewer.
- Approval identity is still a name the client asserts (`--by`). On a remote
  authority (`omo push`), the threshold counts names it is told about; it does
  not authenticate them. Attested approval (ADR-0010 non-goal) is what would
  make the threshold mean "N distinct *people*" across a trust boundary.
  *(Shipped in [ADR-0018](0018-attested-approvals.md) as the opt-in
  `--attested` queue policy.)*
- There is no way to withdraw a single approval yet; a rejection (when a verb
  for it exists) resets the list, and the next `approve` starts fresh.
