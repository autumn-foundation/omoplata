# omoplata user guide: transitioning from git

**omoplata** (`omo`) is a version control system built on a *verified merge
kernel* — its design goal is "no silent wrong answers." Three things make it
different from git:

- It versions **definitions** (functions, types, modules), not files, so it can
  follow a symbol across a rename where git only sees a delete plus an add.
- Its history is **bi-temporal** — an operation log you can query both as-of-now
  and as-of-then, with a real inverse (`op undo`) rather than a reflog you read
  but cannot cleanly reverse.
- Every accepted merge is **independently re-derived and witnessed by a trusted
  kernel**. A merge that cannot be witnessed does not silently ship; it degrades
  to a first-class, inspectable *conflict value*.

This guide is for engineers who know git and want to get productive with `omo`
quickly. Every command block below is **real, executed output** from the built
binary — nothing here is hypothetical. Where output was trimmed, it is noted.

---

## 1. Install / build

Prebuilt binaries of the latest `main` are on the rolling
[`edge` prerelease](https://github.com/autumn-foundation/omoplata/releases/tag/edge)
(Linux x86_64/arm64 static, macOS Intel/Apple silicon, Windows x86_64; ADR-0019).
It is rebuilt on every push to `main`, so it is unstable by design:

```sh
# pick your target: x86_64-unknown-linux-musl, aarch64-unknown-linux-musl,
# x86_64-apple-darwin, aarch64-apple-darwin
curl -fsSL https://github.com/autumn-foundation/omoplata/releases/download/edge/omo-aarch64-apple-darwin.tar.gz | tar xz
./omo-aarch64-apple-darwin/omo --version
```

Or build from source. Build the release binary (it lands at `target/release/omo`):

```sh
cargo build --release
```

Or install `omo` onto your `PATH`:

```sh
cargo install --path crates/omoplata-cli
```

The rest of this guide assumes `omo` is on your `PATH`.

**Optional — structural merge for other files.** Rust and Markdown need nothing else. For `.json`, `.java`, and
other supported languages, `omo` shells out to [Mergiraf](https://mergiraf.org)
if it is on your `PATH`; otherwise it falls back to a line/diff3 merge. Install
it once:

```sh
cargo install mergiraf   # provides `mergiraf` on PATH
mergiraf --version       # mergiraf 0.18.0
```

**Optional — real transformer embeddings.** The semantic commands (`dup`,
`similar`) ship with a deterministic offline hashing embedder by default. To use
the real `all-MiniLM-L6-v2` model, build with the `fastembed` feature (the model,
~87 MB, is fetched from the network on first use):

```sh
cargo build --release --features fastembed
```

Confirm the binary works:

```console
$ omo --version
omoplata 0.1.0
```

---

## 2. Quick start

Initialize a repository and run the everyday loop: stash content as objects,
diff it, structurally merge it, and track definitions.

**Initialize and check status.**

```console
$ omo init repo
Initialized empty omoplata repository in repo/.omoplata

$ cd repo && omo status
On omoplata repository at /…/repo
No workspaces registered (run `omo workspace add <name> <path>`).
```

**Stash content as an object and read it back** (git's `hash-object` /
`cat-file`):

```console
$ printf 'hello world\n' > greeting.txt

$ omo hash greeting.txt
sha256:af1b245b018dc132a0441a20d6eb17920a98354989a9d4941d9e337ec17ff836

$ omo cat sha256:af1b245b018dc132a0441a20d6eb17920a98354989a9d4941d9e337ec17ff836
hello world
```

**Diff two versions.**

```console
$ omo diff base.txt target.txt
@@ -2,1 +2,1 @@
-line two
+line TWO changed
```

**Structurally merge Rust.** Here two branches add *different* functions in the
same spot. `git merge-file` reports a textual conflict; `omo` merges cleanly with
the Rust structural driver:

```console
$ git merge-file -p left.rs base.rs right.rs   # git: textual conflict
… <<<<<<< / ======= / >>>>>>> …
(exit 1)

$ omo merge-file base.rs left.rs right.rs
rust-structural merge: 0 conflict(s)
kernel: admitted (merge certificate: 4 units)
fn alpha() -> i32 {
    1
}

fn beta() -> i32 {
    2
}

fn gamma() -> i32 {
    3
}
(exit 0)
```

Note the `kernel:` line: the structural driver's answer is not taken on trust.
The driver hands the kernel a *merge certificate* (each definition, with the
comments and attributes in front of it, as one unit), and the kernel checks it
before the merge counts as clean. (More on this in §6.) `use` declarations next to
each other merge one by one too; two edits of the same list still conflict
(ADR-0041).

**Markdown** merges the same way where lines alone conflict (ADR-0040). A table row or
a list item that one side changed merges next to one the other side changed, and rows,
items or sections that both sides added at one place all stay if they have different
names: a first cell, a heading, or bold text, code or a link at the start. Two rows with
one id, two additions without names and new steps of a numbered list still conflict.

**Track a definition across a rename** (git sees a modified line; `omo` sees a
renamed definition):

```console
$ omo track old.rs new.rs
renamed compute_area -> area_of_rect (fn)
```

---

## 3. The change workflow: workspaces, submissions, and landing

Omoplata rejects traditional Git-style `commit` and `branch` pointers in favor of **auto-snapshotted workspaces**, **changes**, **typed submissions**, and **merge queue landing** (§5.9, §5.10). Switching between lines of work is a workspace operation — `omo switch` (§3) — not a branch checkout.

### Workspaces and auto-snapshotting

Working copies are associated with per-agent workspaces (`omo workspace add`). Any modification to the working copy is **implicitly auto-snapshotted** into a tree commit when querying or mutating state (P4).

```console
$ omo workspace add w1 /path/to/workdir
added workspace "w1" (dir: /path/to/workdir, change: ws/w1)

$ omo stack --workspace w1
workspace: w1 (change: ws/w1)
  tip commit: sha256:7f...
  stack changes: [ws/w1]
```

A workspace starts with one change. `omo new` puts more on top of it (see
[Stacks](#stacks-several-changes-in-one-workspace-adr-0035)).

#### Ignored files

A snapshot leaves out files that a `.gitignore` in the workspace excludes, so
build output such as `target/` never lands. The patterns work as in git,
including `.gitignore` files in subdirectories. Your global git excludes file is
not read, so everyone's snapshot of the same files is the same.

A file the change already tracks stays tracked, even if a pattern matches it. To
stop tracking one, delete it, run `omo stack`, and create it again. To record a
file a pattern excludes, add a `!pattern` line for it.

#### Executable files and symlinks

A snapshot records whether a file is executable and records a symlink as a link,
without following it. Both survive landing and `omo git bridge`. If two people
change the same symlink or binary file differently, the second landing is refused.

On Windows, a symlink is checked out as a text file holding its target, and a
file keeps the executable bit it had.

An `omo` from before this was recorded cannot read a repository that uses it, so
upgrade every machine that shares one. If an older `omo` imported your git
repository, run `omo git import` again to bring the executable bits and symlinks
back to `trunk`.

#### Seeing what you changed

`omo status` lists the files a workspace changed, and `omo diff` shows the lines:

```console
$ omo status
On omoplata repository at /…/repo

workspace w1 (change ws/w1)
base: trunk when this change was started
  M lib.txt
  A sub/new.txt
2 changed file(s)
The working copy has edits that are not in a snapshot yet (`omo stack` records them).

$ omo diff
--- a/lib.txt
+++ b/lib.txt
@@ -2,1 +2,1 @@
-two
+TWO
--- /dev/null
+++ b/sub/new.txt
@@ -1,0 +1,1 @@
+fresh
```

Unlike `git status`, a snapshot does not empty the list. The comparison is with
what `omo land` merges your change from: the change's last landing, or trunk when
you started it. So the list is what you have not landed yet, and work that others
landed in the meantime is not in it. `--queue <name>` compares with another queue.

#### Deleting files

Delete or rename a file in the workspace and land. `omo status` lists it with `D`,
and the landing takes it off trunk and says so:

```console
$ omo land sub-1
landed submission sub-1: Submission sub-1 landed in queue trunk
reconciled/trunk: 12 file(s) merged clean, 0 carrying 0 conflict value(s)
reconciled/trunk: 1 file(s) deleted: old.txt
```

Only a file the workspace had when you started it or last landed it counts as
deleted. A workspace added without `--from` starts empty, so the trunk files it
never had stay on trunk (ADR-0034).

If someone else changed the file you deleted, or deleted the file you changed,
the landing is refused with `modify/delete` and nothing lands. To delete the new
version, copy it into your workspace, land, then delete it and land again.

`omo push` does not carry deletions: the remote keeps the file and `omo` warns you.

### Stacks: several changes in one workspace (ADR-0035)

A stack is a chain of changes, each on top of the one below. Use one when a task
has parts that should be reviewed or landed on their own. `omo new` starts a
change on top of the current one:

```console
$ omo stack                       # the first part, in ws/w1
$ omo new parser                  # ...edit...
started change parser on top of ws/w1 in workspace w1
$ omo new                         # ...edit...
started change ws/w1.2 on top of parser in workspace w1

$ omo stack
workspace: w1 (change: ws/w1.2)
  tip commit: sha256:72573fc5…
  stack changes: [ws/w1, parser, ws/w1.2]
  @ 2  ws/w1.2  draft
    1  parser  draft
    0  ws/w1  draft
```

`@` is the change you are editing. `omo status`, `omo diff` and `omo show` compare
each change with the one below it.

**Editing a lower change.** Switch to it, edit, and snapshot. The changes above
are rebased:

```console
$ omo switch parser
$ omo stack                       # after an edit
rebased ws/w1.2
...
```

If the edit collides with a change above, that change carries a conflict value
and nothing stops. Take the edit back and the conflict is gone, because every
rebase starts from what you wrote and not from the last rebase. A file that
cannot hold a conflict value (binary, symlink, or deleted on one side) makes the
change above wait on its old version, and `omo` says so.

**Following trunk.** A workspace stays on the content it was started from. `omo
update` replays its stack onto trunk as it is now, and the files follow:

```console
$ omo update
rebased ws/w1
rebased parser
updated [ws/w1, parser] in workspace w1 to the latest trunk
```

If trunk and a change edited the same lines, the files show the conflict, the
change carries it as a value, and the exit code is 3. Edit the markers away to
resolve it, or go back with `omo op undo`. A change that has landed is refused:
start a new workspace from trunk for new work.

**Absorbing fixes.** Often you are at the top and fix something that belongs
lower down. `omo absorb` moves the edits made since your last snapshot to where
they belong:

```console
$ omo absorb
absorbed into ws/w1: src/lib.rs:2 (fn one)
absorbed into parser: src/lib.rs:6 (fn two)
left in ws/w1.2: src/lib.rs:12: no change below wrote what it edits
```

An edit inside a Rust definition goes to the last change that touched that
definition. Any other edit goes to the change that wrote the lines around it.
`omo` does not guess: new files, new definitions, lines from two changes and
edits that would not apply cleanly stay where they are, with the reason. Your
files do not change. Name changes to absorb only into those, and pass `--all` to
move edits you have already snapshotted.

**Rearranging.**

| Command | Effect |
|---------|--------|
| `omo reorder 0` | Swap the changes numbered 0 and 1. If they edit the same lines, the lower one carries a conflict value and the exit code is 3. |
| `omo split src/a.rs` | Keep the edits to `src/a.rs` in the current change and move the rest into a new one on top. |
| `omo fold` | Merge the current change into the one below. |

None of these changes what the stack does as a whole: the tree at the top stays
the same. They refuse to rewrite a change that has landed. Each is one step for
`omo op undo`. To undo a reorder that conflicted, use that rather than a second
`omo reorder`.

**Landing.** Submit the whole stack or any part of it, in one submission or
several:

```console
$ omo submit s1 --title "Parser" ws/w1 parser ws/w1.2
$ omo land s1
```

A change lands only its own edits. You can land one before the changes below it,
and `omo land` notes which one it left behind. After a landing you can keep
editing the stack and submit the changes you touched again.

**Limits.** A stack is edited in one workspace at a time; to build on someone's
stack, use `omo workspace add <name> <path> --from <change>`. `omo push` sends
trees without the stack, so push one submission per change, bottom first.

**Reading history.** `omo log` shows the stack and what landed on a queue,
`omo log <change>` lists a change's revisions, and `omo show <change>` its edits.
`omo show <change>@<seq>` shows an older revision.

### Submissions and Landing

Changes are reviewed via **submissions** (`omo submit`) referencing change IDs, and landed into trunk via **the merge queue** (`omo land`), which transitions changes from `Draft` to `Public` phase:

```console
$ omo submit sub-101 --title "Add definition tracking" c1 c2
submitted sub-101 "Add definition tracking" with 2 change(s) (approved)

$ omo land sub-101
landed submission sub-101: Submission sub-101 landed in queue trunk
```

### Release lines as landing queues (ADR-0009)

Git models a release line as a long-lived branch plus forge-side CI rules
keyed on its name. Omoplata models it as a **named landing queue with a
policy**: what may land, gated by which validator (§3 P9), with what approval
requirement, and whether content still carrying conflict values (§5.4) is
acceptable. Policy lives in the repository (`.omoplata/queues.json`), and
validation runs **before** the `Draft → Public` transition — a failure means
the landing simply never happens, not a broken branch to revert.

Register a release queue with a regression-suite validator (`{}` is replaced
by the materialized content directory):

```console
$ omo queue add release-1.2 --validate './regression.sh {}' --description "the 1.2 release line"
registered queue release-1.2 (approval=required carried=refused validate=./regression.sh {})

$ omo queue list
trunk  approval=required carried=allowed validate=(none) [implicit]
release-1.2  approval=required carried=refused validate=./regression.sh {}
```

A queue name is one ref segment: no `/` or whitespace. If an older version
of omo landed a trunk change inside the new queue's namespace (a change named
`release-1.2/x`, written as `public/release-1.2/x`), `queue add` first moves
that ref to `public/trunk/release-1.2/x` and prints the move, so the new queue
starts with no landings (ADR-0022).

Note the two postures: the implicit `trunk` queue is permissive about carried
conflict values — the fleet keeps landing while a conflict awaits resolution —
while registered queues default strict, which is what a release line wants.

**When does a strict queue refuse?** Whenever the queue would end up *holding*
a conflict value, however it would get there. Two paths are checked on every
way content enters a queue (`omo land`, `omo push`, `omo backport`):

* **produced** — folding the landing onto the queue's *own* merged trunk
  (`reconciled/<queue>`) yields a conflict value;
* **arriving** — the submission's content already contains one.

The check looks at how a file is stored, not at its text (ADR-0032). A test or a
document that contains `<<<<<<<` lines is not conflicted, and lands.

Both apply to every file type: a line-driver conflict in a `.txt` or `.toml`
counts exactly like a structural one in a `.rs`. Carrying is judged against the
*target queue's* base, so content that carries on `trunk` (because a competing
edit landed there) can land **clean** on a release line that never received
that competing edit; it is refused there only once the competing edit has been
landed or backported onto that line too. A backport folds the change onto the
target as a cherry-pick (base = the source queue as the change was authored
against it), refuses if that leaves values on a strict queue, and advances
`reconciled/<target>`.

A release landing gates on approval, then P9 validation of the submission's
**stored** content (materialized from the object store, not the working copy):

```console
$ omo submit sub-207 --title "Fix length parsing" ws/hotfix --pending
submitted sub-207 "Fix length parsing" with 1 change(s) (pending approval)

$ omo land sub-207 --queue release-1.2
error: submission sub-207 is not approved (queue release-1.2)

$ omo approve sub-207 --by kara
approved sub-207 (by kara; 1 approval: kara)

$ omo land sub-207 --queue release-1.2
queue release-1.2: validation PASSED
landed submission sub-207: Submission sub-207 landed in queue release-1.2
```

**Approval thresholds and named reviewers (ADR-0015).** Approvals accumulate,
one per distinct reviewer, and a queue can ask for more than one. `--min-approvals
N` needs N distinct reviewers, `--reviewer NAME` (repeatable) names someone who
must be among them, and `--exclude-author` stops the author's own approval from
counting:

```console
$ omo queue add release-2.0 --min-approvals 2 --reviewer sec-lead --exclude-author
registered queue release-2.0 (approval=2 incl:sec-lead not-author carried=refused validate=(none))

$ omo submit sub-310 --title Harden-parser ws/hotfix --author kara --pending
submitted sub-310 "Harden-parser" with 1 change(s) (pending approval)

$ omo approve sub-310 --by kara
approved sub-310 (by kara; 1 approval: kara)

$ omo land sub-310 --queue release-2.0
error: submission sub-310 is not approved enough for queue release-2.0: it has 0 of 2 required approvals (the author's own approval does not count)

$ omo approve sub-310 --by dev
approved sub-310 (by dev; 2 approvals: kara, dev)

$ omo approve sub-310 --by dev
already approved sub-310 (by dev; 2 approvals: kara, dev)

$ omo land sub-310 --queue release-2.0
error: submission sub-310 is not approved enough for queue release-2.0: it has 1 of 2 required approvals (the author's own approval does not count)

$ omo approve sub-310 --by sec-lead
approved sub-310 (by sec-lead; 3 approvals: kara, dev, sec-lead)

$ omo land sub-310 --queue release-2.0
landed submission sub-310: Submission sub-310 landed in queue release-2.0
reconciled/release-2.0: 1 file(s) merged clean, 0 carrying 0 conflict value(s)
backport available: omo backport sub-310 --to trunk
```

The same gate runs on `omo land` (single and batch), on the authority side of
`omo push`, and on `omo backport`, so a change backported into a stricter queue
must meet that queue's threshold. With only one approval missing a named
reviewer, the error says `it still needs approval from sec-lead`. A queue
registered without these flags keeps the single-approval rule.

**Attested approvals (ADR-0018).** A name after `--by` is only a claim. A
queue registered with `--attested` counts an approval only when the reviewer
signed it with a key the repository trusts for them, over the submission's
content as it is when it lands. Each reviewer makes a key once and gives the
queue owner the public half:

```console
$ omo key generate --out ~/.omo/kara.key
ed25519:3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29
wrote secret key to /home/kara/.omo/kara.key; register the public key with `omo reviewer add <name> ed25519:3b6a…` on the landing authority

$ omo reviewer add kara ed25519:3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29
trusted ed25519:3b6a… for reviewer kara

$ omo queue add release-3.0 --attested --min-approvals 2
registered queue release-3.0 (approval=2 attested carried=refused validate=(none))
```

An approval without a signature is recorded but doesn't count there:

```console
$ omo approve sub-400 --by kara
approved sub-400 (by kara; 1 approval: kara)
$ omo land sub-400 --queue release-3.0
error: submission sub-400 is not approved enough for queue release-3.0: it has 0 of 2 required approvals (1 approval is not attested by a trusted key)

$ omo approve sub-400 --by kara --sign-key ~/.omo/kara.key
already approved sub-400 (by kara; 1 approval: kara)
attested by kara with ed25519:3b6a…
```

`$OMO_SIGNING_KEY` can stand in for `--sign-key`. The signature covers the
submission id, its author, every change's tip commit and the reviewer's name,
so an edit after review (including the auto-snapshot `omo land` takes of a
drifted workspace) makes it stale: the approval stops counting until the
reviewer signs again. A key trusted for one reviewer never counts for another,
and the keyring (`.omoplata/reviewers.json`, `omo reviewer list/remove`) stays
on the repository that holds it: `omo push` doesn't send it, so the remote
checks signatures against its own keys.

The backport story is the same change landing in a second queue — one change
object, two landings, no cherry-pick identity fork. Each queue records its own
public ref, `public/<queue>/<change>` (ADR-0022; trunk's is `public/trunk/<change>`):

```console
$ omo land sub-207
landed submission sub-207: Submission sub-207 landed in queue trunk

$ omo ref list | grep public
public/release-1.2/ws/hotfix sha256:77b05c7c99fb814eeb77321f4e664bd350502e8a4d6e87fb7a745bd4a68d2151
public/trunk/ws/hotfix sha256:77b05c7c99fb814eeb77321f4e664bd350502e8a4d6e87fb7a745bd4a68d2151
```

And a change that fails the queue's validator is refused in-band — nothing
transitions, nothing needs reverting:

```console
$ omo land sub-208 --queue release-1.2
queue release-1.2: validation FAILED
error: queue "release-1.2" validation gate failed: validator exited non-zero
```

### Batching, backports, and the needs-backport query

Several submissions land as one **Tier-0 batch** (§5.10): submissions with
disjoint *definition* support validate as one and land in a single locked
transaction, and after any landing `omo` offers the mechanical backports.
Disjointness is judged at **definition granularity** relative to the queue's
landed state (ADR-0009), so two agents editing *different definitions of the
same file* still batch — the case a fleet hits constantly:

```console
$ omo land sub-a sub-b
batched 2 pairwise-disjoint submission(s) into queue trunk (validated as one)
  landed sub-a: Submission sub-a landed in queue trunk
  landed sub-b: Submission sub-b landed in queue trunk
backport available: omo backport sub-a --to release-1.2
backport available: omo backport sub-b --to release-1.2
```

Two submissions that touch the **same definition** still batch when their edits
are **line-disjoint**: at least one unchanged line lies between every edit of
one and every edit of the other (ADR-0016). One agent changing the first line of
`fn priority_of` and another changing its last line land together, even on a
strict queue, and `reconciled/<queue>` holds both edits. Edits to the same line,
to adjacent lines, or two insertions at the same point are not line-disjoint.
The line merge carries them as a conflict value: a permissive queue lands it, a
strict queue refuses it. Through the library (`land_batch_in_queue`), such a
pair refuses the batch and names the definition and the first overlapping base
line:

```console
error: submissions sub-c and sub-d overlap on 1 path(s) (src/lib.rs (fn priority_of) at base line 3); overlapping changes serialize — land them separately
```

`omo backport` lands an already-landed submission into a second queue with its
**approval carried forward under a certificate** (§5.10). Two witnesses are
admitted, strongest first:

- **identity** — the change's tip is byte-identical to the tip that was reviewed
  and landed, so nothing needs re-review;
- **commutation** (I5) — the change *moved* since it landed because it rebased
  past intervening landings, but every definition the move changed matches the
  source queue's landed history, and no definition the reviewer approved was
  altered. The approval commutes to what lands. (Checked as
  `support(reviewed → current) ∩ support(source queue minus this change →
  current) = ∅`.)

A move that invents a definition present neither in the review nor in the
source queue's landed history was never reviewed anywhere, so it refuses with a
re-review demand naming the definition.

```console
$ omo backport sub-alpha --to release-1.2
backported sub-alpha: Submission sub-alpha landed in queue release-1.2 (approval by auto-reviewer carried forward under 1 certificate(s): 1 identity, 0 commutation)
  ws/alpha: identity: content byte-identical to the tip reviewed and landed in trunk
```

If `sub-alpha` had since rebased past a sibling change that landed a *different*
definition of the same file, its tip would have moved — but only over disjoint
ground, so the approval still commutes:

```console
$ omo backport sub-alpha --to release-2.0
backported sub-alpha: Submission sub-alpha landed in queue release-2.0 (approval by auto-reviewer carried forward under 1 certificate(s): 0 identity, 1 commutation)
  ws/alpha: commutation (Tier-0 disjoint support, I10): the move rebased past 1 definition(s) [shared.rs (fn bar)], each matching trunk's landed history — no definition the review approved was altered
```

A move that instead introduced an unreviewed definition refuses (exit 2):

```console
$ omo backport sub-alpha --to release-3.0
error: change ws/alpha moved since it landed in trunk, and the move disturbed definition(s) the review approved: shared.rs (fn baz). Approval cannot be carried forward — re-review and land the new content.
```

What still needs backporting is a **revset query**, not a branch comparison —
`landed(<queue>)` resolves each queue's public refs (bare `landed()` means
`trunk`):

```console
$ omo revset 'landed(trunk) & ~landed(release-1.2)'
sha256:a786f9439cffed5e1751f357d78df193fb1a7a60d4814b09b7741a4d8c9a5e49
```

— exactly one commit: `sub-beta`'s tip, since `sub-alpha` was just backported.

### The persistent landing queue (ADR-0020)

`omo land` lands now, in your process. When many agents finish work at once,
put it **in line** instead and let one runner land it in arrival order:

```console
$ omo queue enqueue sub-a sub-b
queued sub-a in trunk as #0 (position 1)
queued sub-b in trunk as #1 (position 2)
$ omo queue pending
#0  trunk  sub-a
#1  trunk  sub-b
$ omo revset 'queued()'          # tips of everything waiting for trunk
sha256:3f0c…
sha256:9a12…
$ omo queue run
#0  trunk  sub-a  landed: Submission sub-a landed in queue trunk
#1  trunk  sub-b  landed: Submission sub-b landed in queue trunk
```

Each entry lands through exactly the gates `omo land` applies (approval and
attestation, the validator, the strict carried-conflict rule), evaluated when
the runner reaches it, against the queue's landed state at that moment. A
refused entry is recorded with its reason and the runner moves on, so one bad
submission never blocks the line:

```console
$ omo queue run --queue strict-q
#2  strict-q  sub-a  landed: Submission sub-a landed in queue strict-q
#3  strict-q  sub-b  refused: queue strict-q refuses carried conflict values (1 after reconciling the landing); …
#4  strict-q  sub-c  landed: Submission sub-c landed in queue strict-q
$ echo $?
1
```

Without `--watch`, `omo queue run` drains and exits 0 (all landed clean), 3
(landed, but a queue head carries conflict values) or 1 (something was
refused). `omo queue run --watch [--interval-ms 1000]` keeps running and lands
new entries as they arrive: that is the repository's landing runner. Only one
runner can be active per repository (a second exits 2 with "another landing
runner is already draining"), and enqueues, revsets and even direct `omo land`
keep working while it runs. Add `--json` for one JSON line per outcome.

`omo queue dequeue <id> [--queue Q]` withdraws an entry; `omo queue pending
--history` shows what the runner recently landed or refused. `queued(<queue>)`
composes with the rest of the revset language, e.g. `queued() &
landed(release-1.2)` is work already on the release line that is still waiting
for trunk. If a runner dies after landing an entry but before recording it,
the next run sees the entry already landed at its tip and records it without
landing it twice.

#### Batched draining (ADR-0025)

When many entries wait, `omo queue run --batch N` lands up to `N` of them in
**one** landing: the head and the entries right behind it, as long as they
target the same queue. That is the transaction `omo land a b c` makes: one
approval pass, one validator run over the whole batch, one reconciliation, one
op-log commit.

```console
$ omo queue run --batch 8
#0  trunk  sub-a  landed in a batch of 3: Submission sub-a landed in queue trunk
#1  trunk  sub-b  landed in a batch of 3: Submission sub-b landed in queue trunk
#2  trunk  sub-c  landed in a batch of 3: Submission sub-c landed in queue trunk
```

A batch never overtakes: it is always a prefix of the landing order, and
without `--queue` it stops at the first entry of another queue. It also stops
before an entry already landed at its tip (crash recovery), one whose
submission no longer loads, or one sharing a change with an earlier entry;
those take their own turn. If the queue refuses a batch, the runner retries
its first half, then the first quarter, down to the head alone, so a bad entry
is refused **alone** and its neighbours still land:

```console
$ omo queue run --queue strict-q --batch 4
#2  strict-q  sub-a  landed: Submission sub-a landed in queue strict-q
#3  strict-q  sub-b  refused: queue strict-q refuses carried conflict values (1 after reconciling the landing); …
#4  strict-q  sub-c  landed in a batch of 2: Submission sub-c landed in queue strict-q
#5  strict-q  sub-d  landed in a batch of 2: Submission sub-d landed in queue strict-q
```

A refused batch costs extra attempts (and validator runs), so keep `--batch`
small for a queue that refuses often. The validator of a batched landing sees
every submission's content at once, as it does for `omo land a b c`. The
default is `--batch 1`, one entry at a time. D1-D6 in
`verus/omoplata_landing_queue_model.rs` machine-check the batch selection,
its prefixes and the bisection.


### "Branching" today

A "branch" here is just a second named ref. There is **no `omo branch` verb** —
you name refs directly with `omo ref set`. Store a variant, point a new ref at it,
and now two names coexist:

```console
$ printf 'title: notes\nbody: feature draft\n' > notes.feature.txt

$ omo hash notes.feature.txt
sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120

$ omo ref set feature sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120
#1 set-ref feature -> sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120

$ omo ref list
feature sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120
main sha256:1ef630955351b20cb2c72e3cdcd11a00c74dae5a938c12ec65d85ac1a48e2d3f
```

Query across your "branches" with a revset, and compare their states by diffing
the files directly:

```console
$ omo revset 'main | feature'
sha256:1ef630955351b20cb2c72e3cdcd11a00c74dae5a938c12ec65d85ac1a48e2d3f
sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120

$ omo diff notes.txt notes.feature.txt
@@ -2,1 +2,1 @@
-body: first draft
+body: feature draft
```

Missing verb flagged: `omo branch` (create/list/delete branches by name). Today a
branch is a ref you set by hand; there's no first-class branch command over it.

### "Switching" / "checking out" — `omo switch`

The git muscle memory here is `git switch feature && git pull`: point your
working tree at someone else's line of work and take on everything that has
happened since. In omoplata that is **one command**, `omo switch <target>`:

```console
$ omo switch ws/agent-2 --workspace agent-1
switched workspace agent-1 to change ws/agent-2 (tip sha256:edb7bc02bc90abae6…)
```

It repoints workspace `agent-1` at `<target>` — a teammate's workspace
(`ws/<name>`, or just the bare `<name>`), a change id, a change landed on trunk,
or a **fetched remote change** (`<remote>/<change>`) — and materializes that
change's current tip into `agent-1`'s working directory, so you continue from
their work. Within **one shared repo** (§3), `switch` reads the live op-log
refs, so whatever anyone landed or snapshotted since you last looked is already
visible — there is no separate "pull". Across **separate repos on separate
machines**, that visibility comes from `omo fetch` first — native replication,
no git round-trip (see "Distributed", below).

`switch` will not silently overwrite un-snapshotted edits — if the target
workspace's working copy is dirty it refuses, so you snapshot first (`omo stack`,
which keeps them on your current change) or pass `--force` to discard them:

```console
$ omo switch ws/agent-2 --workspace agent-1
error: workspace agent-1 has uncommitted edits — snapshot them with `omo stack` (they stay on change ws/agent-1) or pass --force to discard and switch
```

Ignored files are not edits, so they never block a switch, and they stay on disk
across it: your build cache and local configuration survive. The one exception is
an ignored file whose path the target change tracks; the tracked version replaces
it.

Once switched, the workspace *tracks* that change: a later `omo stack` snapshots
onto it, which is exactly how two people collaborate on one change. To inspect
stored state without touching your working files, `omo ref list` and `omo cat`
still read refs and object bytes directly.

### Distributed: fetching another repo's work (ADR-0010)

The shared-repo model above is single-machine. To swarm against a **teammate's
repo on another machine**, replicate its landed state — natively, without the
git import/export round-trip:

```console
$ omo remote add origin ../alice-repo
added remote /abs/path/to/alice-repo

$ omo fetch origin
fetched origin: 2 object(s), 1 ref(s) into remotes/origin/*

$ omo switch origin/alice --workspace me
switched workspace me to change ws/alice (tip sha256:4994…)
```

`fetch` copies the object closure of the remote's `public/*` (landed) refs into
your store and records each under `remotes/<name>/*` — content-addressed, so a
re-fetch copies only what is new. Then `omo switch <remote>/<change>` drops your
workspace straight onto that work. Private `ws/*` tips are **not** fetched: a
workspace's in-progress state is not shareable until it lands.

The write path is `omo push`, and it makes the remote the **landing authority**:

```console
$ omo push origin sub-7 --queue trunk
pushed sub-7 to origin (queue trunk): Submission sub-7 landed in queue trunk
```

`push` replicates the submission's content into the remote store, records the
submission (so its approval and any certificates travel), then runs the
*remote's* queue policy against the *remote's* landed state — approval, the
carried-conflict rule, P9 validation, and definition-granular batch
disjointness — and lands under the remote's lock, or refuses:

```console
$ omo push origin sub-pending --queue release-1
error: submission sub-pending is not approved (remote queue release-1)
```

The remote **re-validates content against its own trunk**; it does not trust the
client to have done so, so a push that would not build, collides on a definition
already landed there, or carries conflict values into a strict queue is refused
and mutates nothing. Approval *authenticity* is checked only by queues the
remote registered with `--attested` (ADR-0018): there an approval counts only
if it is signed over the pushed content by a key in the *remote's* reviewer
keyring. Other queues honour the recorded approval as given.

#### Queueing a push on the remote (ADR-0026)

A synchronous push holds your connection through the whole landing, validator
included. When the authority runs a landing runner (`omo queue run --watch
[--batch N]`, see "The landing queue" above), push with `--enqueue` instead:
the remote checks approval at once, records the submission and its tips, and
queues it. Its runner applies the rest of the queue's policy at the entry's
turn.

```console
$ omo push origin sub-7 --enqueue
pushed sub-7 to origin (queue trunk): queued in trunk as #12 (position 3)
$ omo queue pending --remote origin --history
#10  trunk  sub-5
#11  trunk  sub-6
#12  trunk  sub-7
#9  trunk  sub-4  landed: Submission sub-4 landed in queue trunk
```

Pushing the same submission again, unchanged, is safe: the remote answers
`already queued in trunk as #12`. While an entry waits, **its changes are
frozen**: no push (queued or not, yours or anyone's) may move their tips or
replace the submission's record, so the runner lands exactly what was queued.
To change waiting work, withdraw it and push again:

```console
$ omo push origin sub-7 --enqueue
error: push refused: change ws/agent-7 belongs to submission sub-7, waiting in "trunk" as entry #12; …
$ omo queue dequeue sub-7 --remote origin
withdrew sub-7 (#12) from trunk on origin
$ omo push origin sub-7 --enqueue
pushed sub-7 to origin (queue trunk): queued in trunk as #13 (position 3)
```

Over HTTP these are `POST /enqueue`, `GET /queue` and `POST /dequeue`. A
server older than ADR-0026 answers 404 and `omo push --enqueue` says so; it
never falls back to landing.

When two developers change the **same file**, git makes the second one rebase or
rejects the push as a non-fast-forward. omoplata **merges** — and it does so
*automatically as part of landing*. `omo land` (and `omo push`) fold the landing
content through the Tier-2 structural driver against the queue's pre-land base —
the real common ancestor of simultaneous work — and advance the merged trunk
(`reconciled/<queue>`) in the same transaction:

```console
$ omo land sub-a sub-b
landed 2 submission(s) on queue trunk, reconciled into reconciled/trunk (sha256:58f2…)
  landed sub-a: Submission sub-a landed in queue trunk
  landed sub-b: Submission sub-b landed in queue trunk
```

Edits to *different* definitions of one file both survive in the merged tree
(something a last-wins overlay could never represent — `omo switch
reconciled/trunk` to see all of them); *line-disjoint* edits to the *same*
definition merge structurally; and an *incompatible* same-definition pair rides
through as a first-class **conflict value** (§5.4) on a permissive queue instead
of refusing — a strict queue refuses to keep it, so release lines stay clean.
`omo reconcile <id…>` runs the same fold *without* landing, to preview a merge or
produce a merged trunk on demand:

```console
$ omo reconcile sub-a sub-b
reconciled 2 submission(s) on trunk into reconciled/trunk (sha256:8c10…): 0 file(s) merged clean, 1 carrying 1 conflict value(s)
  conflict values in shared.rs (resolve with `omo merge-file` / edit, then re-land)
```

This is the git-beating move, and it's on by default. It is also correct
**across time**: a change is reconciled against the trunk it was actually
authored on, not merely the current head. If a teammate lands something *after*
you snapshot your work but *before* you land, your change still merges cleanly —
the definitions they added are preserved rather than looking reverted. omoplata
recovers your change's true base from the op log (`refs_at` at the change's first
commit), so it works even though the store keeps no commit parents (ADR-0002).
For simultaneous work the base is just the current head, and nothing changes.
Once a change has landed on a queue, its next landing there diffs from its own
landed tree instead (ADR-0023): a workspace can keep editing and re-landing its
change, and only the edit since the last landing is merged.

A remote is reached one of two ways. **Local-path** — a filesystem path (a shared
mount or sibling clone), as above. **Networked** — an `http://` URL of an
`omo serve` daemon, which exposes a repository as the landing authority off-box:

```console
# on the host:
$ omo serve --addr 127.0.0.1:9000
omo serve: /srv/trunk on http://127.0.0.1:9000

# on a client, anywhere that can reach it:
$ omo remote add origin http://host:9000
$ omo push origin sub-7          # lands on the host, through the host's policy
$ omo fetch origin               # pulls the host's landed state back
```

The commands and semantics are identical to the local-path transport — the
server runs the same gates, reconciliation, and land under its own lock; the
client just packages the submission and its object closure and sends them over
HTTP.

**Authentication.** Start the daemon with a bearer token and every request must
present it:

```console
# on the host:
$ omo serve --addr 127.0.0.1:9000 --token s3cret      # or export OMO_TOKEN=s3cret
omo serve: /srv/trunk on http://127.0.0.1:9000 (authenticated)

# on a client — supply the token per-remote, or via the environment:
$ omo remote add origin http://host:9000 --token s3cret
$ omo push origin sub-7
$ OMO_TOKEN=s3cret omo fetch http://host:9000         # env works for ad-hoc targets
```

A request without the token (or with the wrong one) is answered `401`, which the
client surfaces as an error. An open server (no `--token`) accepts all comers —
fine for loopback or a trusted network.

**TLS** is deliberately *not* built into `omo`: terminate it at a fronting proxy
or tunnel (nginx/caddy, an SSH tunnel, a service mesh) and point `omo` at the
local plaintext side. This keeps omoplata's single-dependency-family posture (no
crypto stack) and avoids hand-rolling TLS. Because the token travels in plaintext
on the HTTP hop, it is only meaningful behind such a terminator or on a trusted
segment. The full picture is in [ADR-0010](adr/0010-distributed-omoplata.md).

### Undo and history

The op log is your history, and unlike git's reflog `omo op undo` is a **true
inverse** — it computes and applies the inverse operation and records *that* as a
new op, rather than leaving you a pointer you can read but not cleanly reverse:

```console
$ omo op log
#1 set-ref feature ∅ -> sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120
#0 set-ref main ∅ -> sha256:1ef630955351b20cb2c72e3cdcd11a00c74dae5a938c12ec65d85ac1a48e2d3f

$ omo op undo
#2 undo of #1: set-ref feature ∅ -> sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120
  ref feature: sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120 -> (deleted)

$ omo ref list
main sha256:1ef630955351b20cb2c72e3cdcd11a00c74dae5a938c12ec65d85ac1a48e2d3f

$ omo op log
#2 undo #1
#1 set-ref feature ∅ -> sha256:ef05874983205a31de1a8b0803550fc7c3cd662ad8d38a10c8bcbe60126da120
#0 set-ref main ∅ -> sha256:1ef630955351b20cb2c72e3cdcd11a00c74dae5a938c12ec65d85ac1a48e2d3f
```

The undo (`#2`) removed the `feature` ref, and the log keeps *all three* entries —
history is a bi-temporal record you can query and invert, not a mutable pointer
you rewrite. (More on the op log vs the reflog in §6.)

`omo op undo` takes back one **step**: everything one command recorded. A landing
comes back whole. A snapshot that a stack command such as `omo absorb` takes
first is a step of its own, so undoing the command keeps your edits. Running
`omo op undo` again undoes the undo. To go further back, name the operation to
return to:

```console
$ omo op undo --to 4
```

When a snapshot is undone, the workspace's files go back with it. Edits that are
not in a snapshot yet are kept. If they do not apply to the older files, the undo
is refused and nothing changes.

An undo is also refused if two workspaces would end up editing the same stack.
That can happen when you undo an undo after another workspace switched to one of
the changes. Switch one workspace to another change first.

### Expiring history and collecting garbage (ADR-0029)

Every snapshot stays in the store as long as the op log names it, and the log
names every snapshot it ever recorded. To let old history go, fold the oldest
operations into a **checkpoint**, then collect:

```console
$ omo op expire --keep 2
folded 5 operation(s) into the checkpoint: horizon #0 -> #5, kept the authoring base of 1 change(s)

$ omo op log
#6 set-ref reconciled/trunk ∅ -> sha256:fc2a933361fbf1d10c16b5fb6edb76bb2feab89adb67ed15cf2f559d7959a0f5
#5 set-ref public/trunk/ws/w1 ∅ -> sha256:fc2a933361fbf1d10c16b5fb6edb76bb2feab89adb67ed15cf2f559d7959a0f5 [land change ws/w1 via submission s1]
#4 checkpoint: 1 ref(s), 1 authoring base(s); operations before #5 expired

$ omo gc --dry-run
11 object(s), 2 reachable from 1 root id(s); would remove 0 (0 B), kept 9 younger than 1h

$ omo gc --grace 0
11 object(s), 2 reachable from 1 root id(s); removed 9 (503 B), kept 0 younger than 0s
```

The checkpoint keeps the refs as of the horizon and, for every change that
still has a ref, the landed state it was authored against, so a change written
before the horizon still lands three-way against its own base. The horizon is
lowered until no kept undo names a folded operation, and never passes a git
bridge's last exported state. Before the horizon `omo op undo` reports nothing
to undo, and the log no longer answers "what were the refs then".

`omo gc` treats every object id written anywhere under `.omoplata/` as a root
and follows trees from there. It removes only objects that nothing reaches and
that are older than `--grace` (default `1h`), because another `omo` process
may have stored objects it has not yet recorded. `--dry-run` shows what would
go. Without `omo op expire` first, gc only finds scratch objects nothing ever
named.

### Checking for damage and measuring the trial (ADR-0036)

`omo verify` reads every object the repository names and checks its hash. With
`--git` it also checks the git repository you bridge to: every object must
round-trip, nothing that a ref needs may be missing, and each queue's last bridged
commit must hold exactly the files that landed.

```console
$ omo verify --git .
store:  1338 object(s) read, all intact
git:    1389 object(s) round-trip
git:    trunk at 76c6254 holds what landed (281 path(s))
verify: PASS
```

It exits 1 if anything is damaged or missing. Run it once a day.

The other commands record what they do in `.omoplata/stats.jsonl`, and `omo
stats` reads it:

```console
$ omo stats --since 2026-12-26
Since 2026-12-26 (day 9 of 30)

Conflicts resolved automatically: 8 of 10 (80%) [continue]
  target: continue at 70% or more, stop under 40%
  tier 1, edits commute:      31 (git merges these too, so they are not counted)
  tier 2, structural merge:   8
  tier 3, left to a person:   2
  all files both sides edited: 39 of 41 (95%)

Duplicate flags that are correct: 3 of 4 judged (75%) [in between]
  target: continue at 80% or more, stop under 50%
  12 flag(s), 10.5 a week, 8 not judged yet (see `omo stats flags`)

Corruption: 0 found [continue]
  target: none, and stop at any
  21 check(s) passed on 8 day(s), the last on 2027-01-03

Interop failures: 0

Verdict: none yet, the trial is still running
```

* **A conflict** is a file both sides changed that a plain line merge, like
  git's, cannot settle. The same merge tried again counts once.
* **A duplicate flag** needs a person. `omo stats flags` lists the next ones to
  judge; take them from the top, because their order is random. Then run `omo
  stats judge <id> correct` if both changes do the same job, so that one should
  have reused or dropped its version, and `wrong` if not.
* **Corruption** without a single passed check shows as "no data". If you find an
  edit that went missing, report it with `omo stats incident "<what>"`. If an
  incident was not omo's doing, `omo stats dismiss <id> --reason "<why>"` stops it
  from counting.
* **Several clones** add up with `--also <clone or copied stats.jsonl>`.

`--json` prints the same for scripts.

### What workspaces (M2) landed — and the git verbs still missing

The workspaces milestone **has landed**: `omo workspace add` registers per-agent
working directories over one shared object store, working-copy edits
auto-snapshot into the workspace's change (§3.1), submissions land through named queues
(§3.4), and `omo switch` repoints a workspace at another change and materializes
its tip (see "Switching / checking out", above). The `ref set` / `hash-object`
dance above is the low-level substrate those verbs sit on, not the everyday path.

Of the git-verb ergonomics a git user reaches for by name, `switch` now exists;
the remaining two are deliberate omissions, not pending work:

- **`omo commit`** — there is no message-bearing snapshot verb; workspaces
  **auto-snapshot** instead (P4), so a "commit" is a query/mutation side effect,
  not a command you run. A named `commit` verb may still be added for muscle
  memory.
- **`omo branch`** — intentionally absent. Branches are **not a primary object**
  (§5.9); the primary objects are changes and stacks, and bookmarks are
  read-only interop shadows. There is no plan for locally-mutable branch names.

---

## 4. git → omo command map

| You know (git) | omoplata | Notes |
|----------------|----------|-------|
| `git init` | `omo init [path]` | Creates a `.omoplata/` control dir. |
| `git hash-object -w` | `omo hash <path>` | Prints a `sha256:` object id (`-` reads stdin). |
| `git cat-file -p` | `omo cat <id>` | Blob bytes, or a tree listing. |
| `git repack -a -d` | `omo repack` | Folds loose objects and packs into one compressed pack (ADR-0024, ADR-0027) and prints its stored and uncompressed sizes; `--loose` reverses it for an older `omo`. Unreachable objects are kept. |
| `git reflog expire` + `git gc --prune` | `omo op expire --keep N` + `omo gc` | Fold old op-log history into a checkpoint, then remove objects nothing names that are older than `--grace` (ADR-0029). |
| `git status` | `omo status` | Files the workspace changed since it last landed or started, snapshotted or not (ADR-0033). |
| `git diff` | `omo diff` | The same changes as line diffs; `omo diff <base> <target>` compares two files. |
| `git merge` | `omo merge <base> <left> <right>` | Three-way line merge; conflicts become values, exit non-zero. |
| `git merge-file` | `omo merge-file <base> <left> <right>` | Tier-2 structural merge by extension, then kernel-checked (§6). |
| `git update-ref` | `omo ref set <name> <commit>` | Appends a `SetRef` op to the log. |
| `git show-ref` | `omo ref list` | Lists refs as `name commit` (`(no refs)` on stderr when empty). |
| `git reflog` | `omo op log` | Bi-temporal op log, newest first (§6). |
| *(no clean analog)* | `omo op undo [--to SEQ]` | True inverse of the last step, or of everything after `SEQ`; not just a pointer you read. |
| `git log` | `omo log [change]` | The stack and the queue's landings, or one change's revisions (ADR-0035). |
| `git show` | `omo show [change[@seq]]` | A change's edits against the change below it. |
| `git commit --fixup` + `git rebase --autosquash` | `omo absorb` | Finds the change each edit belongs to and moves it there. |
| `git rebase -i` | `omo reorder` / `omo split` / `omo fold` | One step each, and each can be undone. |
| `git rev-list` / set ops | `omo revset '<expr>'` | `a & b`, `a \| b`, `~a`, `all()`, `heads()`, `draft()`, `public()`, `landed(q)`, `queued(q)`. |
| *(GitHub merge queue)* | `omo queue enqueue <id>` (or `omo push <remote> <id> --enqueue`) + `omo queue run --watch [--batch N]` | Ordered landing by one runner through the queue's policy; refusals are recorded and skipped (ADR-0020); `--batch` lands contiguous entries together and bisects a refused batch (ADR-0025); a queued push is frozen until it lands or is withdrawn (ADR-0026). |
| `git rebase` | `omo rebase <base> <mine> <onto>` | Never fails; overlaps carried as conflict values. |
| *(rebase-as-recorded-value)* | `omo autorebase <base> <mine> <onto>` | Records the move on both time axes + change graph. |
| `git fsck` (round-trip sense) | `omo git verify <git-dir>` | Runs the I9 round-trip gate over every object. |
| `git fast-import` (ish) | `omo git import <git-dir>` | Walks the commit DAG behind the I9 gate; records `git/*` refs and seeds `trunk`. Shallow clones work. |
| `git rev-parse` (git → omo id) | `omo git id <git-oid>` | The omo id of an imported git object (a commit's is its root tree). |
| `git commit` of omo work | `omo git bridge <git-dir>` | Writes omo landings as git commits on `omo/trunk`. |
| `git push` of a feature branch | `omo git publish <git-dir> -b <branch>` | Writes a change as a commit on top of main; then `git push`. |
| `git pull` on a feature branch | `omo git pull <git-dir> -b <branch>` | Merges what others pushed to the branch into your change. |
| `git rebase origin/main` | `omo update` | Replays the whole stack onto the latest trunk; conflicts are carried. |
| `git push <remote> <refspec>` | `omo git push <remote> <refspec> [--from <git-dir>]` | Real pkt-line / receive-pack over local transport; fast-forward only unless `+`/`--force`. |
| `git pull` (merge) into omo work | `omo git import <git-dir> --merge` | Merges git work into a diverged trunk through the kernel gate; the bridge writes the merge commit. |
| `git cat-file --batch` → objects | `omo git export <git-dir> <out>` | Writes a byte-identical git object dir. |
| `git clone file://…` | `omo git fetch <repo>` | Real pkt-line / upload-pack over local transport. |
| *(no analog)* | `omo defs <file.rs>` | Lists Rust definitions with line ranges. |
| *(git: delete+add)* | `omo track <old.rs> <new.rs>` | Definition-level identity across versions (renames). |
| *(no analog)* | `omo admit <base> <left> <right>` | Direct kernel admission with a commutation witness. |
| `git diff --name-only --diff-filter=U` | `omo conflicts --repo .` | Carried conflict values in the landed queue heads; exit 3 if any, `--json` for scripts. |
| `git mergetool` / `git checkout --ours/--theirs` | `omo resolve show/apply` | Base/onto/mine for one definition; `apply --take onto\|mine` or `--with <file>` records, lands and verifies the resolution. |
| *(no analog)* | `omo dup` | Flags work that two workspaces are both doing (§6). |
| `git fsck` | `omo verify [--git <dir>]` | Reads and hashes every named object, and checks bridged commits against what landed (ADR-0036). |
| *(no analog)* | `omo stats` | Conflicts resolved per tier, correct duplicate flags, corruption (ADR-0036). |
| *(no analog)* | `omo similar <query> <files…>` | Semantic ranking of definitions by a query. |

Commands marked *(no analog)* have no git equivalent: they exist because omoplata
works at the definition and value layer, not the file-and-line layer.

---

## 5. Migrating an existing git repo

omoplata reads a real `.git` directory and can write one back out byte-identically,
so you can adopt it incrementally and keep using git side-by-side.

Start from a normal 2-commit git repo:

```console
$ git -C src log --oneline
af07699 Update greeting and add license
91b2360 Initial commit
```

**Verify the round-trip gate (I9).** Before anything is imported, `omo` proves it
can serialize every object back to a byte-identical git object — if it cannot, it
refuses to import. This is the I9 invariant, checked (not assumed):

```console
$ omo git verify src/.git
blobs:   3
trees:   2
commits: 2
tags:    0
total:   7
round-trip gate: PASS
```

**Import** (the gate runs first; import is refused if it fails):

```console
$ omo init omostore
$ omo git import src/.git --repo omostore
imported commits: 2
imported tags:    0
imported trees:   2
imported blobs:   3
refs walked:      2
git -> omoplata mappings: 5
…
```

Import also records the history in the working model (refs, op log, a seeded
`trunk`); the lines it prints for that are shown in
[From import to a workspace, and back to git](#from-import-to-a-workspace-and-back-to-git)
below.

**Fetch over the wire protocol** (local transport). This speaks the real pkt-line
+ `upload-pack` conversation against a local `git upload-pack`, negotiates a full
clone, receives a packfile, and imports through the same I9 gate:

```console
$ omo init fetchstore
$ omo git fetch src --repo fetchstore
advertised refs (2):
  af07699 HEAD
  af07699 refs/heads/master
packfile bytes received: 817
imported commits: 2
imported tags:    0
imported trees:   2
imported blobs:   3
git -> omoplata mappings: 5
…
```

**Get content back out — byte-identical.** Export reconstructs a real git object
directory and re-checks the round-trip against the source:

```console
$ omo git export src/.git exported
exported 7 objects; round-trip vs source: PASS

$ find exported -type f | sort | head
exported/HEAD
exported/objects/3d/75779f4ad5cc33c32249372648c66f0c77b3ea
exported/objects/57/09e451b2301daf7db4fd7e73842895b57373cf
exported/objects/91/b2360e14f628dce356b989772b79c8ca600af1
…
exported/refs/heads/master
```

That output directory is a genuine git object store — you can point git at it.
Because import and export are the same gate in both directions, git and omoplata
can share the same history during a transition.

**Packed (gc'd) repos work too.** After `git gc`, objects live in a packfile;
`omo git verify` decodes the packfile transparently:

```console
$ omo git verify gcsrc/.git
blobs:   3
trees:   2
commits: 2
tags:    0
total:   7
note: 1 packfile(s) decoded and included in the counts above
round-trip gate: PASS
```

### From import to a workspace, and back to git

Import is a migration, not just a copy: the imported history gets omo refs, op
log entries and ids you can name, and an empty `trunk` starts at the imported
tip. Start from a fresh two-commit repo:

```console
$ git -C src log --oneline
3cc9b85 Update greeting and add license
6bc217d Initial commit

$ omo init omostore
$ omo git import src/.git --repo omostore
imported commits: 2
imported tags:    0
imported trees:   2
imported blobs:   4
refs walked:      2
git -> omoplata mappings: 6
op-log entries:   4
id map entries:   8 (see `omo git id <git-oid>`)
  git/HEAD sha256:de8757a06c3cb41bbda44b170ebc85877989ace14acf687808cbcbf83d301def (git 3cc9b85)
  git/heads/main sha256:de8757a06c3cb41bbda44b170ebc85877989ace14acf687808cbcbf83d301def (git 3cc9b85)
trunk: seeded from HEAD (git 3cc9b85); start a workspace on it with `omo workspace add <name> <dir> --from trunk`
```

Every git ref is now an omo ref under `git/` (see `omo ref list` and
`omo op log`), and `trunk` is seeded: `reconciled/trunk` and the landed change
`public/trunk/git-import` point at the imported tip. Pass `--trunk <branch>` to seed
from something other than `HEAD`. The git → omo id map is plain text in
`.omoplata/git/map`, and `omo git id` (or `omo cat`) takes a git oid or prefix:

```console
$ omo git id 3cc9b85 --repo omostore
sha256:de8757a06c3cb41bbda44b170ebc85877989ace14acf687808cbcbf83d301def commit 3cc9b859f08f60f91d411c98cc18243c74fce6f6
```

**Start a workspace on the imported tip**, edit, and land as usual:

```console
$ omo workspace add dev ./dev --from trunk --repo omostore
registered workspace dev at /…/dev (change ws/dev), started from trunk

$ ls dev
LICENSE
README.md
greeting.txt

$ echo 'hello, omo' > dev/greeting.txt
$ omo submit sub-1 --title "Greet omo" ws/dev --repo omostore
submitted sub-1 "Greet omo" with 1 change(s) (approved)
$ omo land sub-1 --repo omostore
landed submission sub-1: Submission sub-1 landed in queue trunk
reconciled/trunk: 3 file(s) merged clean, 0 carrying 0 conflict value(s)
```

**Bridge the landing back into git.** `omo git bridge` writes one git commit per
new trunk state since the last run, parented on the commit trunk came from, and
fast-forwards `omo/trunk` (or `--branch <name>`) in the git repository.
Executable files and symlinks are written as such, and unchanged directories are
reused from the parent commit. The
commit subject is the submission title:

```console
$ omo git bridge src --repo omostore
a5a6353 Greet omo  (omo sha256:d1a452a5c7dd)
bridged 1 commit(s) to refs/heads/omo/trunk at a5a6353 (2 git object(s) written, 2 reused)

$ git -C src log --oneline omo/trunk
a5a6353 Greet omo
3cc9b85 Update greeting and add license
6bc217d Initial commit
```

Publish it over the git wire protocol with `omo git push`, no `git push`
needed. It speaks `receive-pack` to the destination, sends only the objects it
lacks, and prints git's report for each ref:

```console
$ omo git push origin.git omo/trunk:main --from src
3cc9b85..a5a6353 refs/heads/main
packfile: 3 object(s), … byte(s)
```

A branch only fast-forwards: if the remote moved on, the ref is refused
(`! refs/heads/main (non-fast-forward (fetch first, or force))`) and the
command exits 1, leaving the remote alone. A leading `+` on the refspec, or
`--force`, overrides that; an existing tag is never moved without it.
`:<branch>` deletes a remote branch. `--from` names the git repository to push
from (default: the current directory). Plain `git push origin omo/trunk:main`
works too. Bridging is
incremental (a second run with nothing new reports `up to date`), never moves a
branch that changed in git, and refuses the branch checked out in a worktree.
The author defaults to `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL`; pass
`--author "Name <email>"` to override.

To keep going in both directions, run `omo git import` again: trunk
fast-forwards to the new git tip when it descends from the last bridged commit
and omo has nothing unbridged. Otherwise import says why it left trunk alone.

**When both sides moved** (someone pushed to git while omo landed work), add
`--merge` (ADR-0014). Import merges the git tip into trunk over their best
common ancestor, path by path; a file both sides edited goes through its merge
driver and the kernel gate, so two Rust edits to different functions combine.
The next bridge writes it as a real merge commit, and pushing `omo/trunk` to
the git branch is a fast-forward:

```console
$ omo git import src --repo omostore
…
trunk: not moved (trunk and git f41447d have both moved since they last agreed; rerun with `--merge` to merge them, or merge the bridged branch in git)

$ omo git import src --repo omostore --merge
…
trunk: merged HEAD (git f41447d) over base 645d083: 1 path(s) from git, 1 merged through the kernel gate; run `omo git bridge` to write the merge commit

$ omo git bridge src --repo omostore
1defad8 Add wave  (omo sha256:db74ebf6ad2a)
ac84292 Merge git main (f41447d) into omo trunk  (omo sha256:f40165a8ea60)
bridged 2 commit(s) to refs/heads/omo/trunk at ac84292 (4 git object(s) written, 1 reused)

$ git -C src log --oneline --graph omo/trunk
*   ac84292 Merge git main (f41447d) into omo trunk
|\
| * f41447d Add hello
* | 1defad8 Add wave
|/
* 645d083 Initial commit
```

If the merge conflicts (both sides changed the same lines, one deleted a file
the other changed, both changed a binary file, or one added a file where the
other added a directory), import lists each path as
`conflict (<kind>): <path>`, exits 1, and leaves trunk alone. Merge
`omo/trunk` into the git branch in git instead; the next import fast-forwards.

### Changes as pull requests (ADR-0037)

`omo git bridge` publishes what landed in omo. If pull requests are merged on a
git host instead, let `trunk` follow `main` and publish changes before they land:

```console
$ git fetch --prune origin
$ omo git import . --trunk origin/main --repo ../store
$ omo workspace add parser ../parser --from trunk --repo ../store
# ...edit in ../parser...
$ omo git publish . -b parser --workspace parser -m 'Add the parser' --repo ../store
published [ws/parser] to parser at 5b1120f
push it with `git push origin parser`
```

The branch holds one commit on top of `main` with this change's edits. Other
changes, landed in omo or not, are not on it. Name changes before `-b` to publish
several, or one from the middle of a stack. Publish again after more edits and the
branch gets another commit, so a push never needs `--force`.

- **`main` moved.** Fetch and import again. The next publish merges `main` into the
  branch. If that conflicts, publish exits with 1 and writes nothing. Run `omo
  update`, resolve the conflict in the workspace, and publish again.
- **Someone pushed to the branch.** Publish refuses rather than take their commit
  off. `git fetch`, then `omo git pull . -b parser` merges it into your change. The
  same command continues a branch in a new omo repository. If the branch holds
  several changes and another one would undo their commit, the pull is refused:
  `omo switch` to the topmost change, or the one with the edit, and pull there.
- **The pull request was merged.** `git fetch --prune`, import, delete the local
  branch, and start a new workspace from trunk.

The branch must not be checked out: use `git switch --detach` in the clone.

**Shallow clones** (`git clone --depth N`, the CI default) import too. Their
boundary commits become roots, exactly as git treats them, and
`omo git export` writes the same `shallow` file back:

```console
$ git clone -q --depth 1 file://$PWD/src shallow
$ omo git import shallow --repo s2
imported commits: 1
…
shallow boundary: 1 commit(s) imported as roots (their parents are not in this clone; `git fetch --unshallow` imports the full history)
…
```

---

## 6. Concepts a git user must reframe

### Conflicts are values, not marker-soup you must resolve now

In git a conflict halts you: you get `<<<<<<<` markers and must resolve before you
can proceed. In omoplata a conflict is a *first-class value* carried forward —
merges and rebases never fail and never block. `omo rebase` replays your change
and, where it overlaps, carries the conflict as data:

```console
$ omo rebase base.txt mine.txt onto.txt      # independent edits
ONTO
b
c
MINE
rebase: clean

$ omo rebase base.txt mine2.txt onto2.txt    # overlapping edits
a
<<<<<<< mine
MINE
=======
ONTO
>>>>>>> onto
c
d
rebase: 1 conflict(s) carried
```

In a repository, the markers are a *rendering*. The stored conflict is a value
with its base and both sides, and it travels with the change until someone
resolves it (ADR-0032). In practice:

- `omo switch reconciled/trunk` writes a carried conflict as a marker block. Edit
  the block away and land the change to resolve it, or leave it and it is still
  the same value.
- If you remove only some of a block's markers, `omo submit` and `omo land` stop
  and name the file, so a half-finished resolution cannot land.
- If the file's own text contains seven-character markers, the real conflict is
  written with longer ones, such as `<<<<<<<< left`. They stay that long in
  this working copy even if you delete that text.
- Marker lines you type into a file that has no conflict are only text.

### Finding and resolving carried values: `omo conflicts` and `omo resolve` (ADR-0011)

A permissive queue lands work that carries values. `omo land` exits 0 (the
landing succeeded) and says so on stderr; scripts should read the count from
`--json` instead:

```console
$ omo land s2 --json | jq .reconciled.carried
1
```

List every carried value in the landed queue heads, with no workspace needed:

```console
$ omo conflicts --repo .          # same as: omo resolve list
[trunk] lib.rs greeting lines 1-5 (index 0): 1 line(s) onto | 1 line(s) mine
1 conflict value(s) carried
$ echo $?
3
```

See the three versions behind one value. *onto* is the landed mainline (the
block's left side), *mine* the incoming change (its right side), and *base* the
common ancestor, which the markers do not show:

```console
$ omo resolve show lib.rs --def greeting
lib.rs greeting in reconciled/trunk, lines 1-5 (index 0)
--- base (common ancestor)
pub fn greeting() -> &'static str { "hello" }
--- onto (landed mainline; left side)
pub fn greeting() -> &'static str { "hello from w1" }
--- mine (incoming change ws/w2; right side)
pub fn greeting() -> &'static str { "hello from w2" }
```

Resolve it. `--take onto|mine` keeps a side; `--with <file>` (or `--with -` for
stdin) replaces the whole marker block with your edit. `omo resolve apply`
records a `resolve` operation in the op log, submits the result as a
`resolve/<queue>/<seq>` change, lands it through the queue's normal gates, and
then re-checks a fresh materialization of `reconciled/<queue>`:

```console
$ omo resolve apply lib.rs --def greeting --take mine
resolved lib.rs greeting in reconciled/trunk (take mine) as change resolve/trunk/9, op #9
landed submission resolve-trunk-9: Submission resolve-trunk-9 landed in queue trunk
verified: a fresh materialization of reconciled/trunk (sha256:ff23…) no longer carries it; 0 value(s) remain in the queue
```

Guards: an empty resolution (which would delete both sides) is refused unless
you pass `--allow-delete`; an edit that still contains marker lines is refused
unless you pass `--allow-markers` (for a file that is about markers);
if `reconciled/<queue>` moves while you resolve, nothing is recorded. Pass
`--pending` to submit the resolution for review instead of landing it. When a
file carries several values, pick one with `--def` or `--index`.

**Exit codes** (every command): `0` success, `1` fresh conflict, `2` usage or
runtime error, `3` success with conflict values carried. `omo conflicts`,
`omo reconcile`, `omo merge-file` and `omo resolve list/show` return `3` when
values are present; `omo land` and `omo resolve apply` return `0` and report
counts in `--json`.

### Kernel admission and downgrade: untrusted proposer, trusted kernel

A structural merge driver (Rust-native, or Mergiraf) is an *untrusted proposer*.
Whatever it produces is handed to a small **trusted kernel**, and the same gate
runs inside `omo land`, `omo push` and `omo reconcile`, so nothing reaches a
trunk unchecked. The kernel admits a proposal in one of two ways:

- **Merge certificate.** The driver cuts each file into units (for Rust, each
  definition together with the doc comments, attributes and blank lines in front
  of it) and states each unit's merged text. The kernel checks that the units
  account for every byte of all three inputs, that each unit's result is one the
  rules allow (both sides agree, only one side changed it, or the kernel's own
  line merge of that unit), that every side's order is kept, and that the units
  add up to the proposed file. This is how two agents' appended functions are
  admitted (`kernel: admitted (merge certificate: N units)`).
- **Commutation witness.** The proposal equals the kernel's own whole-file line
  merge, and the edits commute:

```console
$ omo merge-file b2.rs l2.rs r2.rs           # edits to two separate fns
rust-structural merge: 0 conflict(s)
kernel: admitted (commutation witness: 1 hunks p, 1 hunks q)
fn alpha() -> i32 {
    100
}

fn beta() -> i32 {
    200
}
```

Mergiraf reports only a merged file, so `omo` derives its certificate from the
outside: it lines the output up against the three inputs, line by line, and
cuts them into units the kernel checks the same way. Two agents appending
methods to one Python or JavaScript class are admitted like the Rust case:

```console
$ omo merge-file base.py left.py right.py
mergiraf merge: 0 conflict(s)
kernel: admitted (merge certificate: 3 units)
class A:
    def a(self):
        return 1

    def b(self):
        return 2

    def c(self):
        return 3
```

When the kernel cannot admit a proposal but has a clean line merge of its own,
it uses that instead (`kernel: … proposal not admitted (…); using the kernel's
own line merge`). Otherwise a "clean" driver result is **downgraded**. When
Mergiraf combines two JSON fields it adds a comma after the previous last key,
a line neither side wrote. The line-aligned certificate cannot explain that
line, so the kernel honestly downgrades rather than trust the proposer:

```console
$ git merge-file -p l.json b.json r.json     # git: textual conflict, exit 1
…
$ omo merge-file b.json l.json r.json
mergiraf merge: 0 conflict(s)
{
  "name": "widget",
<<<<<<< left
  "version": "1.0.0",
  "author": "alice"
=======
  "version": "1.0.0",
  "license": "MIT"
>>>>>>> right
}
kernel: downgraded to conflict (mergiraf proposal not independently witnessed: no certificate; not the kernel's witnessed line merge)
```

This is the "no silent wrong answers" rule in action: a merge only ships as clean
when the trusted kernel can prove it, not because a tool said so. You can also run
the kernel directly with `omo admit` — disjoint edits are witnessed, overlapping
edits become a conflict value:

```console
$ omo admit base.txt left.txt right.txt      # disjoint
A
b
c
d
E
admitted: commutation witness (support: 1 hunks p, 1 hunks q)

$ omo admit base.txt lo.txt ro.txt           # overlapping
a
<<<<<<< left
LEFT
=======
RIGHT
>>>>>>> right
c
d
e
conflict: 1 region(s)
```

### Provisional merges + CI demotion (P9)

Even a kernel-admitted merge can be treated as *provisional pending dynamic
validation*. Pass `--validate <cmd>`: the merged output is materialized to a temp
file and your command (a build, a test, a linter) runs against it. Pass, and the
merge is accepted; fail, and it is **demoted to a semantic conflict** rather than
accepted:

```console
$ omo merge-file --validate 'true' b2.rs l2.rs r2.rs
rust-structural merge: 0 conflict(s)
kernel: admitted (commutation witness: 1 hunks p, 1 hunks q)
…merged output…
dynamic validation PASSED
(exit 0)

$ omo merge-file --validate 'false' b2.rs l2.rs r2.rs
rust-structural merge: 0 conflict(s)
kernel: admitted (commutation witness: 1 hunks p, 1 hunks q)
<<<<<<< left
…
||||||| base
…
=======
…
>>>>>>> right
dynamic validation FAILED: demoted to semantic conflict (validator `false` exited non-zero)
(exit 1)
```

In practice `<cmd>` is your CI job; a red build turns a syntactically-clean merge
into an honest conflict.

### The bi-temporal op log vs git's reflog

Every ref change is an operation in a log you can query and *invert*. Unlike a
reflog, `op undo` is a true inverse that itself becomes a recorded op:

```console
$ omo ref set main    sha256:da5ce…2462
$ omo ref set feature sha256:6d8a7…b50f
$ omo op log
#1 set-ref feature ∅ -> sha256:6d8a7…b50f
#0 set-ref main    ∅ -> sha256:da5ce…2462

$ omo op undo
#2 undo of #1: set-ref feature ∅ -> sha256:6d8a7…b50f
  ref feature: sha256:6d8a7…b50f -> (deleted)

$ omo ref list
main sha256:da5ce…2462
```

`autorebase` records a rebase on *both* time axes — a `Rebase` op (transaction
time) and a supersession edge in the change graph (valid time):

```console
$ omo autorebase base.txt mine.txt onto.txt --change feature
ONTO
b
c
MINE
autorebase: new tip sha256:94acd…9014
autorebase: clean
op-log: #1 rebase feature sha256:be5ad…5238 -> sha256:94acd…9014 onto sha256:25068…5733 (clean)

$ omo op log        # the Rebase op is persisted
#2 rebase feature … (1 conflict(s))
#1 rebase feature … (clean)
#0 set-ref feature ∅ -> sha256:be5ad…5238
```

Set operations over refs come from `revset`:

```console
$ omo revset 'main | feature'
sha256:6d8a7…b50f
sha256:da5ce…2462
```

### Definition-level identity vs line diffs

Rename a function and git shows you a deleted line and an added line — it has no
notion that the definition persisted:

```console
$ git diff --no-index old.rs new.rs
-fn compute_area(w: f64, h: f64) -> f64 {
+fn area_of_rect(w: f64, h: f64) -> f64 {
     w * h
 }
```

`omo track` works at the definition layer and reports the *identity*:

```console
$ omo track old.rs new.rs
renamed compute_area -> area_of_rect (fn)
```

`omo defs` is the primitive underneath — it lists a file's definitions with their
kinds and line ranges:

```console
$ omo defs shapes.rs
struct Rectangle (lines 1-4)
impl Rectangle (lines 6-10)
fn Rectangle::area (lines 7-9)
fn helper (lines 12-14)
```

The same definition-awareness powers the semantic layer. `omo dup` flags two
agents implementing the same thing *before* they textually collide:

```console
$ omo dup --repo .
compared 14 new definition(s) in 2 workspace(s)
0.93  workspace alice (src/teams.rs:load_teams) ~ workspace bob (src/lib.rs:Teams::read)  [3f2a91bc]
```

It compares only the Rust definitions that each workspace newly wrote since its
base (the one `omo status` names), in every change of its stack. Definitions that
a workspace edited, moved, or took over with `--from` are not new, and test
functions and definitions under 20 words are left out (ADR-0038). Once one of the
two lands, it is no longer in flight and the pair is not shown.

The id at the end is for `omo stats judge 3f2a91bc correct` (or `wrong`), which
says whether the flag was right (ADR-0036).

Given files, `dup` compares every definition in them, and `similar` ranks
definitions against a query. With the default offline embedder:

```console
$ omo dup --threshold 0.5 alice.rs bob.rs
0.64  alice.rs:rectangle_area ~ bob.rs:area_of_rect

$ omo similar "compute the area of a rectangle" alice.rs bob.rs
0.5459 alice.rs:rectangle_area
0.4905 bob.rs:area_of_rect
0.2968 bob.rs:parse_config
0.1523 alice.rs:greet
```

With real embeddings (`--features fastembed` build, `--real-embeddings` flag) the
ranking sharpens — the two area functions pull far ahead of the unrelated
`parse_config` / `greet`, which drop to near zero:

```console
$ omo similar --real-embeddings "compute the area of a rectangle" alice.rs bob.rs
using real embeddings (all-MiniLM-L6-v2, 384-dim)
0.6462 alice.rs:rectangle_area
0.5289 bob.rs:area_of_rect
-0.0028 bob.rs:parse_config
-0.0839 alice.rs:greet

$ omo dup --real-embeddings --threshold 0.5 alice.rs bob.rs
using real embeddings (all-MiniLM-L6-v2, 384-dim)
0.79  alice.rs:rectangle_area ~ bob.rs:area_of_rect
```

The real model's absolute similarities run lower than lexical overlap, so pass a
lower `--threshold` (e.g. `0.5`) when using `--real-embeddings`.

---

## 7. Current limitations (honest)

This build implements the design doc's core end to end but is explicit about
what is not yet the real thing:

- **Stacks stay in one repository.** `omo push` sends each change's tree but not
  what it is stacked on, so the remote may see a conflict between changes of one
  submission that edit the same lines (§3). `omo split` works by whole files, and
  `omo absorb` knows definitions only in Rust.
- **No `commit` / `branch` verbs — by design.** Workspaces (M2) landed
  (`omo workspace`, `omo stack`, `omo switch`, auto-snapshotting), so the everyday
  path is workspaces + changes + submissions, not the hand-assembled `hash-object`
  / `ref set` loop. `omo switch` now swaps a workspace's working tree to another
  change's tip. But there is still no `omo commit` (auto-snapshot replaces it) and
  no `omo branch` (branches are deliberately not a primary object, §5.9). See
  §3's "git verbs still missing".
- **The landing queue is a file and a polling runner, not a socket daemon.**
  `omo queue enqueue` + `omo queue run [--watch]` give standing membership,
  arrival-order landing, one runner at a time and the `queued()` revset
  (ADR-0020), and `--batch N` lands contiguous entries together (ADR-0025),
  and `omo push --enqueue` hands pushed work to the authority's queue
  (ADR-0026), but the runner polls rather than being notified. `omo land` also still
  lands immediately, without waiting its turn. Approvals are counted per distinct reviewer
  (ADR-0015) and are attested only on `--attested` queues (ADR-0018); elsewhere
  a reviewer is a name the client asserts. Signing keys are plain files. Backport carries
  approval across moved content under an I5 commutation certificate (a changed
  definition must match the source queue's landed history). Batch landing
  admits two edits to one definition only when they are line-disjoint (an
  unchanged line between them, ADR-0016); edits inside one definition are not
  merged at the AST level.
- **Git transport is local, and the bridge writes into a local repo.** There are no networked (http/ssh) git socket transports: `omo git bridge` writes commits into a local git repository, and `omo git push` publishes them over the local `file://` / path transport (a real pkt-line / receive-pack push with an undeltified packfile). Pushing from a shallow clone works only when the remote already has the shallow boundary commits. Concurrent git-side and omo-side work merges with `omo git import --merge` (ADR-0014), but a merge that conflicts must still be done in git: conflict values are not carried into git. `omo git fetch` works over the local `file://` / path transport — a real pkt-line / upload-pack clone — and full packfile/delta decoding (`OFS_DELTA`/`REF_DELTA`) is supported across `omo git fetch`, `import`, `verify`, and `export`.
- **Real embeddings need the network on first use.** The offline default is a
  deterministic hashing stand-in (fully reproducible, no download). The real
  `all-MiniLM-L6-v2` model requires `--features fastembed` and a one-time ~87 MB
  fetch; after that it runs locally.
- **Formal proofs are partial.** The kernel's core is **machine-checked in Verus** —
  I1b (diff faithfulness / round-trip) and I5 (commutation soundness, including
  multi-hunk, length-changing patches through the coordinate rebase) verify with
  no `assume`/`admit`/`external_body`. `omo git push`'s ref-update rule and the
  "remote stays connected" property of its packs are checked too (P1-P5,
  `verus/omoplata_push_model.rs`). So is I6 on the saved change graph (J1,
  `verus/omoplata_stack_model.rs`). The remaining invariants — I1a, I7,
  the rest of I8, I11, I12 — are guarded by **property and round-trip tests** against
  the shipping code, not yet proven. The Verus module checks a faithful model of
  the algorithm; the shipping functions stay trusted-by-testing with the proptests
  as their differential oracle.
- **Structural merge coverage.** Tier-2 structural merge is native for
  Rust and Markdown (ADR-0040); other languages go through Mergiraf when it is on `PATH`, else a line/diff3 fallback.
  Mergiraf's output is admitted only when a line-aligned certificate explains it
  (ADR-0013 §4); output with a line neither side wrote is downgraded.
- **AletheiaDB is external-by-design.** The bi-temporal storage engine is an
  external system this build integrates against rather than reimplements.
- **Packs are compressed, not deltified.** Batches (snapshots, imports,
  fetches, pushes) are stored as packs (ADR-0024), and each object in a pack is
  deflated when that makes it smaller (ADR-0027), but there are no deltas
  between objects. Unreachable objects go only when you ask: `omo op expire`
  then `omo gc` (ADR-0029); nothing expires history automatically, and a log
  with a checkpoint cannot be read by an older `omo`. A repository
  written by this `omo` needs `omo repack --loose` before an older `omo` (from
  before packs, or before compressed packs) can read it; the reverse needs
  nothing, since loose objects and uncompressed packs stay readable and the
  next `omo repack` compresses them.

---

*Every command block in this guide was executed against scratch repositories with
the release binary; object ids and byte counts are the real values produced.*
