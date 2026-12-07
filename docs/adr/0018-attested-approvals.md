# ADR-0018: Attested approvals — signed, content-bound reviews checked against the authority's keyring

**Status:** accepted. Closes the "attested approval" non-goal of
[ADR-0010](0010-distributed-omoplata.md) and the consequence ADR-0015 left
open ("the threshold counts names it is told about").

## Context

ADR-0015 lets a queue require N distinct approvals and named reviewers. But a
reviewer is whatever string follows `omo approve --by`, and `omo push` ships
the submission, approvals included, to the remote landing authority, which
counts them as given. Since ADR-0017 that authority can be a forge reachable
over the internet. Anyone who can push can write
`--by alice --by bob --by sec-lead` and meet any threshold. Inside one
trusted repository that is a convention; across a trust boundary it is no
control at all.

There is a second gap even locally: an approval names no content. A
submission approved on Monday and edited on Tuesday lands on Tuesday's
content with Monday's approval.

## Decision

### 1. An approval can carry a signature over what was reviewed

A reviewer holds an ed25519 key (`ed25519-dalek` 2, strict verification).
`omo approve <id> --by NAME --sign-key PATH` (or `$OMO_SIGNING_KEY`) records
the approval as before and attaches an `ApprovalAttestation { reviewer, key,
signature }` to `Approval::Approved::attestations`. The signature covers an
`ApprovalStatement`, serialized as compact JSON with a fixed field order:

| Field | Why it is signed |
|-------|------------------|
| `domain: "omoplata-approval-v1"` | the signature can't be replayed as anything else |
| `submission` | no replay onto another submission |
| `author` | author exclusion can't be dodged by renaming the author afterwards |
| `changes: [(change, tip)]` | the approval covers exactly this content-addressed content |
| `reviewer` | the attestation can't be relabelled to someone else |

Because tips are content-addressed commits, **any edit after review makes the
attestation stale**: it no longer verifies, and simply stops counting. The
reviewer re-signs the new content. `attestations` is omitted from the JSON
when empty, so unsigned submissions read and write exactly as before.

`omo key generate --out PATH` writes a secret key file (`0600` on Unix,
refusing to overwrite without `--force`) and prints the public key
(`ed25519:<hex>`). `omo key show PATH` prints it again.

### 2. The authority's keyring is the trust root

`.omoplata/reviewers.json` maps reviewer names to trusted public keys. It is
managed only on the repository itself (`omo reviewer add NAME KEY`,
`list`, `remove NAME [KEY]`), under the repository lock, and is **never sent
by push or fetch**: a client can't vouch for its own keys. One key may be
trusted for only one reviewer (`WorkError::KeyTrustedForOther`), so one
signer can never count as two people.

### 3. Queues opt in with `--attested`

`QueuePolicy` gains `require_attested` (`omo queue add --attested`, shown as
`approval=1 attested`; conflicts with `--no-approval`; omitted from
`queues.json` when false). On such a queue a reviewer counts toward the
threshold, and satisfies a `--reviewer`, only if they are **attested**: some
attestation names them, is signed by a key the keyring trusts for *that*
name, and verifies over the submission as it stands at land time. Author
exclusion still applies on top.

The evidence is a type, `AttestedReviewers`, whose only constructors are
`verify(submission, tips, keyring)` and `none()`. The gate is
`QueuePolicy::check_approval_with(submission, &AttestedReviewers)`;
`check_approval` is the same gate with no evidence, so it refuses on an
attested queue (fail-closed). `QueueGates` and `BatchGates` carry the
keyring, and `land_submission_in_queue` / `land_batch_in_queue` derive the
evidence themselves from the change graph's tips, so no landing path can hand
the gate a set it did not verify. The CLI loads the keyring for `omo land`
(single and batch), the authority side of `omo push` (and so `omo serve` and
a forge through `sync::respond`), and `omo backport`.

Errors stay specific: `it has 0 of 1 required approvals (1 approval is not
attested by a trusted key)` and `it still needs attested approval from
sec-lead`. Exit code 2, like every refused landing (ADR-0011).

### 4. Verified twin

`verus/omoplata_attestation_model.rs` (22 verified, no `assume` / `admit` /
`external_body`) models the attested set, the keyring and the gate, with
signature verification abstracted as a per-attestation verdict:

- **A7** a pass means N distinct, recorded, eligible reviewers, each witnessed
  by an attestation that is trusted for them and verifies.
- **A8** the attested gate implies the ADR-0015 gate, for any evidence.
- **A9** without `require_attested` the evidence is ignored: exactly ADR-0015.
- **A10** an untrusted or non-verifying attestation never changes the attested
  set, so never changes a verdict.
- **A11** no evidence, no landing, on an attested queue.
- **A12** `keyring_add` keeps one key per reviewer, so distinct attested
  reviewers were vouched for by distinct keys.
- **A13** the executable gate computes exactly the spec gate.

Mutating the model breaks it: dropping the trust check from the witness, or the
attestation clause from the named-reviewer check, each fails verification.

## Consequences

- An `--attested` queue's `--min-approvals 2` now means two distinct key
  holders the authority trusts signed this exact content, across a trust
  boundary. Queues without the flag behave exactly as before.
- Rebasing or editing after review needs a fresh signature to land on an
  attested queue. Attested approvals are not carried forward through the
  ADR-0009 commutation certificate; a backport into an attested queue needs
  signatures over the content as it is now (identical content keeps them
  valid).
- The secret key is a plain file. Keeping it in an agent or hardware token is
  future work, as is binding a reviewer to a forge account instead of (or as
  well as) a key.
- The author field is still the submitter's assertion. It is signed, so it
  can't change after review, but a reviewer who is also the submitter can
  still name someone else as author before anyone signs.
- No key revocation history: removing a key from the keyring stops it counting
  for every future landing, including submissions already signed with it.
