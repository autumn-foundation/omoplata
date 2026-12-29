# omoplata

**A version control system built on a verified merge kernel — *no silent wrong
answers*.** omoplata treats the *definition* (a function, type, or module), not
the file, as the unit of version control; records history that is bi-temporal and
queryable in both valid time (what was true) and transaction time (what was
believed); and reads and writes the git object format so it can be smuggled in as
a backend behind existing tooling. Every accepted merge is checked; everything
else degrades to an honest, first-class conflict.

> **Status: implementation in progress.** This repository implements the core of
> [`Omoplata_design_doc.md`](Omoplata_design_doc.md) end to end through the `omo`
> CLI — an 8-crate workspace covering the object store, patch algebra, definition
> identity, the bi-temporal operation log, Tier-2 merge drivers, git interop, and
> the semantic layer, plus the **working model** (§5.9: per-agent workspaces,
> auto-snapshotting, `omo switch`, stacks of changes with `absorb`, `reorder`,
> `split` and `fold`) and the **review-and-landing layer** (§5.10,
> ADR-0009: submissions with approvals, named merge queues with per-queue policy,
> Tier-0 batch landing at definition granularity, and certified backports). It is
> honest about its reductions: the merge kernel's
> **invariants I1b and I5 are machine-checked in Verus** (I5 including the
> length-changing rebase case, against a model of the shipping code; see
> ADR-0003 and [`verus/`](verus/)) and the
> semantic layer uses a **deterministic hashing embedder** as its offline default,
> with **real transformer embeddings available behind an opt-in `fastembed`
> feature** (ADR-0006). The per-language structural-merge fallback is the
> real **Mergiraf** tool, integrated as a PATH-detected shell-out driver with the
> built-in line/diff3 driver as the no-tool fallback (ADR-0004). See
> [Reductions](#reductions-from-the-design-doc-in-this-build) for the full list of
> what is and is not yet implemented.

**New to omoplata?** The [User guide](docs/user-guide.md) walks a git user through
installing `omo`, an everyday quick start, a git → omo command map, migrating an
existing git repo, and the concepts (conflicts-as-values, kernel admission, the
bi-temporal op log) — with every example shown as real executed output.

## Install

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

Or build from source. Build the release binary (lands at `target/release/omo`):

```sh
cargo build --release
```

Or install the `omo` binary onto your `PATH`:

```sh
cargo install --path crates/omoplata-cli
```

Release builds use fat LTO and a single codegen unit, so a full build takes a
minute or so longer than a dev build. To measure performance, run
`bench/workload.sh` (whole commands against `target/release/omo`) or
`cargo bench -p omoplata-sem -p omoplata-drivers` (criterion micro-benchmarks);
see [ADR-0021](docs/adr/0021-release-build-profile.md).

## Command reference

`omo --help` lists every subcommand; `omo --version` prints the version.
Commands that operate on a repository take `--repo DIR` (defaulting to the current
directory); `init`/`status` take a positional path.

### Repository and objects

| Command | Description | Example |
|---------|-------------|---------|
| `omo init [path]` | Create a new omoplata repository (a `.omoplata/` control dir). | `omo init myrepo` |
| `omo status [path] [--workspace WS] [--queue Q]` | List the files each workspace added (`A`), modified (`M`) or deleted (`D`) against its base: the change's last landing on the queue, or the queue's head when the change was started (ADR-0033). Ignored files are left out. | `omo status myrepo` |
| `omo hash [--repo DIR] <path>` | Store a file as a blob and print its `sha256:` id (`-` reads stdin). | `omo hash README.md` |
| `omo cat [--repo DIR] <id>` | Print a stored object: blob bytes, or a tree listing. | `omo cat sha256:…` |
| `omo repack [--loose] [--repo DIR]` | Fold loose objects and packs into one compressed pack and print its stored and uncompressed sizes (ADR-0024, ADR-0027; also migrates a repository from before packs or before compression). `--loose` writes every packed object back as a loose file, for an older `omo`. | `omo repack` |
| `omo verify [--git DIR] [--repo DIR]` | Look for damage: read and hash every object the repository names, and with `--git` check that the git repository round-trips, that it lost no object a ref needs, and that each bridged commit holds exactly what landed. Exit 1 if not (ADR-0036). | `omo verify --git .` |
| `omo gc [--grace 1h] [--dry-run] [--repo DIR]` | Remove objects that no file under `.omoplata/` names, directly or through a tree, and that are older than the grace period; pack the survivors (ADR-0029). Run `omo op expire` first to let old snapshots go. | `omo gc --dry-run` |

### Workspaces and Changes (§5.9)

| Command | Description | Example |
|---------|-------------|---------|
| `omo workspace add <name> <dir> [--from <target>]` | Register a working copy directory for an agent/user workspace; `--from trunk` starts it on trunk's merged head (e.g. an imported git history). | `omo workspace add w1 ./wc --from trunk` |
| `omo workspace list` | List all active registered workspaces and their working directories. | `omo workspace list` |
| `omo workspace remove <name>` | Unregister a workspace. | `omo workspace remove w1` |
| `omo diff [--workspace WS] [--queue Q]` | Show a workspace's changes against the same base as `omo status`, as line diffs (ADR-0033). | `omo diff --workspace w1` |
| `omo stack [--workspace WS]` | Auto-snapshot working copy modifications into a tree commit (P4), leaving out files `.gitignore` excludes unless they are already tracked (ADR-0030), rebase the changes above the edited one, and show the stack (ADR-0035). | `omo stack --workspace w1` |
| `omo switch <target> [--workspace WS] [--force]` | Repoint a workspace at another change (a teammate's `ws/<name>`, a change id, or a landed change) and materialize its live tip into the working dir — the one-liner to switch to someone's work and pull in what landed since. Refuses to clobber uncommitted edits unless `--force`; ignored files stay on disk. | `omo switch ws/agent-2 --workspace agent-1` |
| `omo new [name] [--workspace WS]` | Start a new change on top of the current one. Edits from then on go into it. | `omo new parser` |
| `omo update [--workspace WS] [--queue Q]` | Replay the workspace's stack onto the queue as it is now, bringing in what landed or was imported since it was started. Exits 3 if a change now carries conflict values (ADR-0037). | `omo update` |
| `omo absorb [change...] [--all]` | Move the edits made since the last snapshot (`--all`: every edit in the current change) into the change below that last touched the definition, or that wrote the lines around them. What belongs to no single change stays, with the reason. Files on disk do not change. | `omo absorb` |
| `omo reorder <index>` | Swap the changes at `index` and `index + 1`, counted from 0 at the bottom. Exits 3 if a change now carries conflict values. | `omo reorder 0` |
| `omo split <path...> [--change C] [--name N]` | Keep the edits to the paths in the change and move the rest into a new change on top of it. | `omo split src/lexer.rs` |
| `omo fold [change]` | Merge a change into the one below it. | `omo fold` |
| `omo log [change] [--queue Q] [-n N]` | Show a workspace's stack and what landed on a queue, or one change's revisions. | `omo log` |
| `omo show [change[@seq]]` | Show one change: its state and its edits against the change below it. | `omo show parser` |

### Submissions and Merge Queue (§5.10)

| Command | Description | Example |
|---------|-------------|---------|
| `omo submit <id> --title "..." <change...>` | Create a review submission for change ID revsets with approval certificates; `--pending` leaves it awaiting review instead of auto-approving. | `omo submit sub-101 --title "Add auth" ws/w1` |
| `omo approve <id> [--by NAME] [--sign-key PATH]` | Record NAME's approval. Approvals accumulate, one per distinct reviewer (ADR-0015). `--sign-key` (or `$OMO_SIGNING_KEY`) also signs it over the submission's current content (ADR-0018). | `omo approve sub-101 --by mark --sign-key ~/.omo/mark.key` |
| `omo key generate --out PATH` / `omo key show PATH` | Generate a reviewer's ed25519 signing key (secret file `0600`, public key printed as `ed25519:…`), or print a key file's public key (ADR-0018). | `omo key generate --out ~/.omo/mark.key` |
| `omo reviewer add <name> <key>` / `list` / `remove <name> [key]` | Manage the keys this repository trusts for each reviewer on `--attested` queues. Never pushed or fetched; one key per reviewer (ADR-0018). | `omo reviewer add mark ed25519:3b6a…` |
| `omo land <id>... [--queue NAME]` | Land approved submission(s) through a named merge queue (default `trunk`), transitioning phase from `Draft` to `Public` (`--json` prints a report including the carried-value count). The queue's policy gates the landing (approval, carried conflict values, P9 validation). Landing **auto-reconciles** (ADR-0010 Phase 3): the content is structurally merged against the queue's pre-land base and the `reconciled/<queue>` merged trunk advances in the same transaction — two agents editing different definitions of one file both land and both survive; line-disjoint edits to the *same* definition (an unchanged line between them) merge and batch, even on a strict queue (ADR-0016); an incompatible pair rides through as a conflict value on a permissive queue, and a strict queue refuses to keep it. | `omo land sub-101 sub-102 --queue release-1.2` |
| `omo backport <id> --to <queue>` | Land an already-landed submission into a second queue, carrying its approval forward with a certificate — *identity* (content byte-identical to the reviewed tip) or *commutation* (moved, but every changed definition matches the source queue's landed history, so nothing reviewed was altered); an invented, unreviewed definition demands re-review. Target queue gates still apply. | `omo backport sub-101 --to release-1.2` |
| `omo queue add <name>` | Register a landing queue with its policy: `--validate CMD` (P9 validator, `{}` = content dir), `--allow-carried`, `--no-approval`, `--min-approvals N`, `--reviewer NAME` (repeatable), `--exclude-author`, `--attested` (count only approvals signed by a trusted key, ADR-0018), `--description`. Registered queues default strict (carried values refused); the implicit `trunk` is permissive. | `omo queue add release-1.2 --validate './regression.sh {}'` |
| `omo queue list` | List queues (including the implicit `trunk`) with their policies. | `omo queue list` |
| `omo queue enqueue <id...> [--queue Q]` / `dequeue <id> [--remote R]` / `pending [--history] [--json] [--remote R]` | Put submissions in line to land, withdraw one, or list what is waiting (and, with `--history`, what the runner recently landed or refused). Gates run when the runner reaches an entry (ADR-0020). `--remote` withdraws from or lists a remote's queue (ADR-0026). | `omo queue enqueue sub-101 --queue release-1.2` |
| `omo queue run [--queue Q] [--watch] [--interval-ms N] [--batch N] [--json]` | The repository's single landing runner: land waiting entries oldest first through each queue's policy, record a refusal and move on. `--batch N` lands up to N contiguous entries of one queue in one landing and bisects a refused batch down to its head (ADR-0025). Drains and exits 0 / 3 (carried) / 1 (something refused); `--watch` keeps landing new entries until interrupted. A second runner exits 2 (ADR-0020). | `omo queue run --watch --batch 8` |

### Remotes and distribution (ADR-0010, Phase 1)

| Command | Description | Example |
|---------|-------------|---------|
| `omo remote add <name> <target> [--token T]` | Register another omoplata repository as a named remote — a filesystem path (local-path transport), an `http://host:port` URL of an `omo serve` daemon, or an `https://host/path` URL of a forge hosting the repository (networked transport, ADR-0017). `--token` supplies the bearer token (a daemon token or a forge access token). | `omo remote add origin http://host:9000 --token T` |
| `omo remote list` / `omo remote remove <name>` | List or drop registered remotes. | `omo remote list` |
| `omo serve [--addr A] [--token T]` | Serve a repository as a networked **landing authority** over HTTP (ADR-0010): clients `fetch`/`push` against `http://<addr>`. `--token` (or `OMO_TOKEN`) requires `Authorization: Bearer <T>` on every request; without it the server is open (loopback / trusted network). TLS is terminated at a fronting proxy/tunnel, not built in. `--addr 127.0.0.1:0` picks a free port. | `omo serve --addr 127.0.0.1:9000 --token T` |
| `omo fetch <remote>` | Replicate a remote's landed (`public/*`) state (over a path or `http://`): copy the object closure into the local store and record each tip under `remotes/<name>/*` via the op log. Idempotent (content-addressed); private `ws/*` refs are not fetched. Then `omo switch <name>/<change>` drops onto a teammate's remote-landed work — no git round-trip. | `omo fetch origin` |
| `omo push <remote> <id> [--queue Q] [--enqueue]` | Land a local submission on a remote through *its* landing policy (the remote is the authority, ADR-0010): replicate the submission's content (over a path or `http://` to an `omo serve` daemon), then run the remote's approval/carried/validator/disjointness gates against the remote's landed state and land under its lock — or refuse with the reason. Content is re-validated by the remote, not trusted. `--enqueue` puts it in the remote's landing queue for its runner instead, approval checked at once; a waiting entry's changes cannot be moved by any push until it leaves the queue (ADR-0026). | `omo push origin sub-101 --queue release-1.2` |
| `omo reconcile <id...> [--queue Q]` | Reconcile *without* landing: fold submissions into one merged tree against **the trunk each change was authored on** (recovered from the op log — correct even for a change built on an older trunk), carrying same-definition conflicts as **values** (§5.4) instead of refusing, and write the `reconciled/<queue>` head you can `omo switch` onto (ADR-0010 Phase 3). `omo land`/`omo push` do this automatically. Exit 0 clean, 3 carrying values, 2 error; `--json` for scripts. A strict queue refuses to keep them. | `omo reconcile sub-a sub-b` |
| `omo queue remove <name>` | Remove a queue from the registry (landed refs are kept). | `omo queue remove release-1.2` |

### Definitions

| Command | Description | Example |
|---------|-------------|---------|
| `omo defs <file.rs>` | List the Rust definitions in a file as `<kind> <path> (lines A-B)`. | `omo defs src/lib.rs` |
| `omo track <old.rs> <new.rs>` | Report definition identity across two versions: added / deleted / renamed / modified / unchanged. | `omo track old.rs new.rs` |

### Merge

| Command | Description | Example |
|---------|-------------|---------|
| `omo diff <base> <target>` | Show the line diff turning `base` into `target`, unified-ish. | `omo diff a.txt b.txt` |
| `omo merge <base> <left> <right>` | Three-way line merge; conflicts render as markers and exit non-zero. | `omo merge base left right` |
| `omo merge-file <base> <left> <right>` | Tier-2 driver merge chosen by extension: `.rs` uses the Rust structural driver (definition granularity, recursing into `impl`/`mod`/`trait` members); `.md` merges by table row, list item and section where lines conflict (ADR-0040); supported other files use the Mergiraf shell-out when it is on `PATH`, else the line fallback. Inputs may carry conflict values (§5.4): they ride through untouched definitions (exit 3, `carried forward`) instead of degrading the merge. | `omo merge-file base.json left.json right.json` |
| `omo conflicts [<file>] [--repo DIR] [--queue Q] [--json]` | List conflict values, each pinned to the definition containing it: in a working file, or with `--repo`/`--queue` in the landed `reconciled/<queue>` heads (no workspace needed). Exit 0 = none, 3 = values present, 2 = error (ADR-0011). | `omo conflicts --repo .` |
| `omo resolve list\|show\|apply` | Resolve carried conflict values in a queue's landed state (ADR-0011): `list` them; `show` base/onto/mine for one definition; `apply --take onto\|mine` or `--with <file>` records a `resolve` op, lands the result through the queue, and verifies it from a fresh materialization. | `omo resolve apply src/lib.rs --def greeting --take mine` |

### History and revsets

| Command | Description | Example |
|---------|-------------|---------|
| `omo ref set <name> <commit> [--repo DIR]` | Point a ref at a commit (appends a `SetRef` op to the log). | `omo ref set main sha256:…` |
| `omo ref list [--repo DIR]` | List the current refs as `name commit`. | `omo ref list` |
| `omo op log [--repo DIR]` | Print the bi-temporal operation log, newest first. | `omo op log` |
| `omo op undo [--to SEQ] [--repo DIR]` | Undo the most recent step still in effect, such as a whole landing, or everything after operation `SEQ`. Files follow a change whose snapshot is undone; edits not in a snapshot are kept (ADR-0035). | `omo op undo` |
| `omo op expire (--keep N \| --before SEQ) [--repo DIR]` | Fold the oldest operations into a checkpoint that keeps the refs and each live change's authoring base; undo and as-of queries stop at the horizon (ADR-0029). | `omo op expire --keep 1000` |
| `omo revset <expr> [--repo DIR]` | Evaluate a revset expression (`a & b`, `a \| b`, `~a`, `all()`, `heads()`, `draft()`, `public()`, `landed(<queue>)`, `queued(<queue>)`, `id:<hex>`). `landed(release-1.2) & ~landed(trunk)` is the "needs backporting to trunk" query; `queued()` is what waits in the trunk landing queue (ADR-0020). | `omo revset 'landed(trunk) & ~landed(release-1.2)'` |

### Git interop

| Command | Description | Example |
|---------|-------------|---------|
| `omo git verify <git-dir>` | Run the I9 round-trip gate over every loose object; prints per-type counts and `PASS`/`FAIL`. | `omo git verify path/.git` |
| `omo git import <git-dir> [--repo DIR] [--trunk REF] [--merge]` | Enforce the gate, walk the commit graph from refs, and import every reachable object (commits/tags/trees/blobs). Shallow clones import with their boundary as roots. Records each git ref as a `git/*` omo ref in the op log, saves the git ↔ omo id map, and seeds an empty `trunk` from `HEAD`. With `--merge`, a trunk that diverged from git is merged with the tip through the kernel gate (exit 1 on conflict, ADR-0014). | `omo git import path/.git --merge` |
| `omo git id <git-oid> [--repo DIR]` | Print the omo id of an imported or bridged git object (a commit's is its root tree). | `omo git id 3cc9b85` |
| `omo git bridge <git-dir> [--queue Q] [--branch B] [--author "N <e>"]` | Write omo landings into a git repo as commits on `omo/<queue>`, fast-forward only and incremental (a merged git commit becomes a second parent); then `omo git push`. | `omo git bridge . && omo git push ../origin.git omo/trunk:main` |
| `omo git publish <git-dir> [change...] --branch B [-m MSG]` | Write changes that have not landed as a commit on a git branch, for a pull request: their edits on top of the main that trunk was imported from. Publishing again adds a commit. Refused if the branch has content omo does not hold; exits 1 on a conflict with main (ADR-0037). | `omo git publish . -b parser` |
| `omo git pull <git-dir> --branch B [--workspace WS]` | Merge what others committed to a pull request branch into the workspace's change, or continue a branch this repository never saw. | `omo git pull . -b parser` |
| `omo git push <repo> <refspec>... [--from GIT-DIR] [--force]` | Push git refs over the wire protocol (pkt-line + `receive-pack`, local transport, ADR-0005): sends only the objects the remote lacks in a v2 packfile and prints git's per-ref report. A branch only fast-forwards and an existing tag never moves unless the refspec has `+` or `--force`; exit 1 if any ref is rejected. `:<dst>` deletes. | `omo git push ../origin.git omo/trunk:main` |
| `omo git log <git-dir>` | Print the imported commit graph newest-first as `<short-oid> <subject>  (parents: …)`. | `omo git log path/.git` |
| `omo git export <git-dir> <out-dir>` | Import then exact-mode export every object back out as loose objects; prints `exported N objects; round-trip vs source: PASS/FAIL`. | `omo git export path/.git out/` |

### Semantic

| Command | Description | Example |
|---------|-------------|---------|
| `omo dup [file.rs]... [--threshold T]` | Flag work that two workspaces are both doing, before it collides: compares the definitions each one newly wrote (ADR-0038). Given files, compares everything in them. | `omo dup` |
| `omo stats [--since DATE] [--also PATH]... [--json]` | Measure the daily-use trial: conflicts resolved per merge tier, duplicate flags that are correct, corruption and interop failures, each against its target (ADR-0036). | `omo stats --since 2026-12-26` |
| `omo stats flags [--all] [--limit N]`, `omo stats judge <id> correct\|wrong` | List duplicate flags in sampled order, and say whether one was right. | `omo stats judge 3f2a91bc correct` |
| `omo stats incident <what> [--interop]`, `omo stats dismiss <id> --reason WHY` | Report damage omo did not notice, or stop counting an incident that was not its doing. | `omo stats incident "edit lost after landing s4"` |
| `omo similar <query> <file.rs>... [--top K]` | Rank definitions by similarity to a free-text query. | `omo similar "area of rectangle" a.rs` |


`--real-embeddings` uses a real transformer model (`all-MiniLM-L6-v2`, 384-dim)
instead of the deterministic hashing stand-in. It requires the binary built with
`--features fastembed`; on first use the model (`model.onnx` ≈ 87 MB) is fetched
from HuggingFace and the ONNX Runtime from the `ort.pyke.io` CDN (both reachable
through the proxy in this environment). Without the feature, or if the hosts are
unreachable, the flag prints a note and falls back to the hashing stand-in.

## Architecture

A Cargo workspace named `omoplata`, decomposed in dependency order (§7 of the
design doc). The verified boundary is `omoplata-algebra`; everything above it is
an untrusted proposer that can produce a rejected proposal or a degraded conflict,
never a silently wrong merge.

| # | Crate | Responsibility | Design doc |
|---|-------|----------------|-----------|
| 1 | `omoplata-store` | Content-addressed object store: blobs, trees, canonical serialization, verified read-back. | §5.1, §7 #1 |
| 2 | `omoplata-algebra` | Canonical diff, patch algebra, commutation checker, conflicts-as-values — the verified core. | §5.2, §5.4, §7 #2 |
| 3 | `omoplata-identity` | Change graph, supersession, phases, and the definition graph with structural matching. | §5.3, §5.5, §7 #3 |
| 4 | `omoplata-work` | Working model: the bi-temporal operation log, total undo, and the revset engine. | §5.6, §5.8, §7 #4 |
| 5 | `omoplata-drivers` | Tier-2 structural merge (Rust via tree-sitter; Markdown via `pulldown-cmark`; Mergiraf shell-out for 45+ other languages) with a line/diff3 fallback — untrusted by design. | §4, §7 #5 |
| 6 | `omoplata-git` | Git object codec (blobs/trees/commits/tags), round-trip fidelity gate (I9), commit-graph import, and exact-mode export. | §7 #6, P8 |
| 7 | `omoplata-sem` | Embedding pipeline, semantic search, and duplicate-work detection. | §5.7, §7 #7 |
| 8 | `omoplata-cli` | The `omo` binary: command dispatch and the revset front-end. | §7 #8 |

## Design-doc traceability

Each soundness-relevant invariant from §6 is currently guarded as noted. Per
ADR-0003, I1b and I5 are **machine-checked in Verus** against a faithful model
([`verus/`](verus/)), I5 including the general length-changing rebase case; the
remaining invariants are guarded by executable
property or round-trip tests against the shipping code — the adversarial battery
§6 describes running against "the executable code". The Verus module verifies a
model of the algorithm shape; the shipping functions themselves stay
trusted-by-testing, with the proptests as their differential oracle.

| Invariant | Meaning | Where | Current guard |
|-----------|---------|-------|---------------|
| I1b | Diff faithfulness: `apply(a, diff(a,b)) == b` | `omoplata-algebra` | **Verus-checked (model)** + property test (round-trip) |
| I5 | Commutation soundness: commuting patches yield the same tree in either order | `omoplata-algebra` | **Verus-checked (model), general length-changing case** + property test (both orders) |
| I6 | Supersession well-formedness: the change graph is acyclic, no orphaned obsolescence | `omoplata-work` (saved graph), `omoplata-identity` | **Verus-checked (model, J1)** + property tests over random op logs |
| I7 | Op-log invertibility: `undo ∘ op ≡ identity` on repository state | `omoplata-work` | Property/unit tests |
| I9 | Git round-trip fidelity: `export(import(x)) ≡ x` bit-identically | `omoplata-git` | Round-trip gate (tested, not proven — as designed) |
| I11 | Trivia conservation: merged comment tokens equal the union of both sides modulo base | `omoplata-drivers` | Structural-merge tests |
| I12/P9 | Dynamic validation: kernel admission is provisional; a failing validator demotes the merge to a Tier-3 semantic conflict rather than accepting it | `omoplata-algebra::validation`, CI `dynamic-validation` job | Unit + CLI tests; repo CI job as the concrete validator |

## Reductions from the design doc in this build

This build scaffolds the design doc's core faithfully but stands several external
systems and the formal-proof layer in with honest reductions. Read this section as
the definitive statement of what is *not* yet the real thing:

- **Verus formal proofs → checked for I1b and I5, partial overall (ADR-0003).** Verus
  `0.2026.07.21.1beb0fa` builds and runs in this environment, so the "not
  installable" premise is retired. **I1b (diff faithfulness/round-trip) is now
  machine-checked** in Verus against a faithful `Seq<int>` model
  ([`verus/`](verus/), `verified, 0 errors`), and **I5 (commutation
  soundness) is proven in general**, for multi-hunk, length-changing patches
  through the coordinate rebase. I6 is checked on
  the saved change graph (ADR-0035). I1a, I7, the rest of I8 beyond `commute`,
  I11 and I12 remain proof obligations guarded by property tests, not yet
  machine-checked. The Verus module checks a *model* of the algorithm shape; the
  shipping `diff`/`apply`/`commute` stay trusted-by-testing, with the proptests
  as their differential oracle. The design doc's "proven kernel" claim is thus
  *delivered for I1b and I5*, and approximated elsewhere.
- **Real embedding model: opt-in, hashing stand-in by default (ADR-0006).** The
  semantic layer (`dup`, `similar`) uses a deterministic hashing embedder behind a
  pluggable `Embedder` trait as its **offline default**. A **real** transformer
  model (`all-MiniLM-L6-v2`) is now available behind the opt-in `fastembed`
  feature / `--real-embeddings` flag, since HuggingFace and the ONNX Runtime CDN
  proved reachable here; it is off by default so the default build stays offline
  and deterministic. On a semantic duplicate with different vocabulary the real
  model scores 0.72 where the stand-in scores 0.35 (and mis-ranks it below an
  unrelated pair) — the lexical-only limitation the stand-in still has by default.
- **AletheiaDB substrate → loose-object store, external-by-design (ADR-0002).**
  The object store is a git-style loose-object directory rather than an
  AletheiaDB engine — and this is not a shortfall. §3 P7 is explicit that
  *"omoplata does not build a storage engine; it defines a schema"*: AletheiaDB
  is an external substrate omoplata *targets*, not something the design doc
  specifies enough to build. So the loose store is the concrete v1 substrate,
  `Repository::{read,write}_object` is the swap-in point for a real AletheiaDB
  backend, and the bi-temporal / typed-embedding capabilities the doc ascribes
  to AletheiaDB are realized at the *schema* level here — by `omoplata-work`'s
  bi-temporal op log (§5.6) and `omoplata-sem`'s typed embeddings (§5.7) over
  the object store. The schema exists even though the named engine does not;
  building that engine is out-of-scope-by-design (ADR-0002, R5). Since
  ADR-0024 the store is packed: batches write one pack plus a sorted index,
  single writes stay loose files, and `omo repack` folds both into one pack.
  Since ADR-0027 each packed object is deflated when that makes it smaller
  (the store is about 2.3x smaller after a `git import`, 3.3x after
  `omo repack`). Packs are not deltified. `omo op expire` folds old op-log
  history into a checkpoint and `omo gc` then removes objects nothing names
  any more (ADR-0029, H1-H3 and S1-S4 Verus-checked).

**Since this section was first written, several items moved from "not yet" to
shipped** — recorded here so the reductions stay honest:

- **The working and landing layer is real, not scaffolded.** `omo workspace` /
  `stack` / `switch` (§5.9) and `omo submit` / `approve` / `land` /
  `backport` / `queue` (§5.10, ADR-0009) drive the change-graph end to end:
  submissions carry approvals, landing is the `Draft → Public` phase transition,
  named queues gate on per-queue policy (P9 validator, approval, carried-conflict
  rule), `omo land a b c` batches **pairwise-disjoint changes at definition
  granularity** (two agents editing different definitions of one file batch),
  and `omo backport` carries approval forward under an identity certificate.
- **Stacks are real (ADR-0035).** A workspace holds a chain of changes saved in
  the op log. Editing a lower one rebases those above it and carries conflicts
  as values, `omo absorb` / `reorder` / `split` / `fold` rewrite the stack, and a
  change can land before the ones below it. J1-J10 are Verus-checked. A push does
  not carry the stack, only the trees.
- **Pull requests are a first-class way out (ADR-0037).** Where git's `main` is
  the authority, `omo git publish` puts one change on one branch, `omo git pull`
  takes review commits back, and `omo update` follows `main`. This repository is
  developed that way ([`docs/daily-use.md`](docs/daily-use.md)). O1-O7 are
  Verus-checked.
- **Conflicts-as-values propagate through the merge path** (§5.4, P3): the Rust
  structural driver merges at definition granularity **recursing into
  `impl`/`mod`/`trait` members**, carries pre-existing conflict values through
  untouched definitions (`omo merge-file` reports them, exits 3), and
  `omo conflicts <file>` lists them pinned to their definitions. `omo rebase` /
  `omo autorebase` carry conflicts as values through the change graph and op log
  rather than blocking. A landed conflict is stored as its own object kind, not
  as marker text, so files that merely mention `<<<<<<<` are never conflicted
  and a strict queue can land them (ADR-0032, V1-V6 Verus-checked).
- **Kernel admission is a live boundary on every merge path (ADR-0013):** every
  clean driver proposal, in `omo merge-file` and in the reconciliation behind
  `omo land` / `omo push` / `omo reconcile`, passes one admission gate. The
  kernel admits it by a **merge certificate** (every input byte accounted for,
  each unit merged by an admissible rule, every side's order kept; Verus C1-C5)
  or by a whole-file commutation witness; otherwise the kernel's own clean line
  merge replaces it, or it is downgraded to a Conflict. `omo admit` runs the
  kernel directly.

**Genuinely still reduced or not implemented from the design doc:**

- **The landing queue is a file plus one polling runner, not a socket daemon.**
  `omo queue enqueue` gives standing membership, `queued()` sees it, and
  `omo queue run [--watch]` is the single runner that lands entries in arrival
  order through each queue's policy (ADR-0020, Q1-Q6 Verus-checked);
  `--batch N` lands contiguous entries of one queue together and bisects a
  refused batch so refusals stay individual (ADR-0025, D1-D6).
  `omo push --enqueue` queues a pushed submission on the authority for its
  runner, with waiting work frozen against later pushes (ADR-0026, W1-W6).
  The runner polls for new entries; the IPC daemon of ADR-0008 Option C
  remains future work.
- **Approvals are attested only where a queue asks.** Queues can require N
  distinct approvals, named reviewers, and exclude the author's own approval
  (ADR-0015). A queue registered with `--attested` (ADR-0018) counts only
  approvals signed with `omo approve --sign-key` over the submission's current
  content by an ed25519 key its own keyring trusts for that reviewer, so a
  remote authority checks who approved. Other queues still count the names the
  client asserts. Keys are plain files (no agent or hardware token), and an
  attested approval is not carried through a commutation backport. **Batch disjointness and backport certificates use identity/support
  witnesses**, not the general I5 commutation certificate (future work, ADR-0009).
- **Diverged git and omo work merges, but conflicts go to git (ADR-0014).**
  `omo git import --merge` merges git-side work into a diverged trunk through
  the kernel gate and the bridge writes a two-parent commit; a merge that
  conflicts is refused (exit 1) rather than carried, because git cannot hold
  conflict values. A conflict trunk already carries is written to git as marker
  text and read back as the same value (ADR-0032).
- **Mergiraf certificates are line-aligned.** A clean Mergiraf merge carries a
  certificate derived by lining its output up against the three inputs
  (ADR-0013 §4), so two appends to one Python or JS class are admitted. A
  Mergiraf output with a line neither side wrote (for example the comma JSON
  needs after the previous last key) cannot be certified and is downgraded.
- Git **packfile/delta decoding** (index v2, packfile v2/v3, `OFS_DELTA`, `REF_DELTA`) and **wire-protocol fetch over local transport** (`omo git fetch`) are implemented, closing the I9 `import → export → bit-identical` loop across both loose and packed objects. **Wire-protocol push over local transport** (`omo git push`, `receive-pack` with a whole-object packfile writer; ref-update rule and remote connectivity Verus-checked as P1-P5) is implemented too. Outstanding git future work is **networked (`http`/`ssh`) socket transports** (not offline-testable), delta compression of pushed packs, and pushing from a shallow clone to a remote that lacks the boundary commits.
- Structural drivers for **languages beyond Rust and Markdown**, any **server/forge**, and any
  **UI beyond the CLI** are explicitly out of v1 scope.

## Development

Every CI step is a `cargo xtask` task, so CI reproduces locally (see
[`xtask/README.md`](xtask/README.md) and ADR-0028):

```sh
cargo xtask ci           # fmt check, clippy -D warnings, full test suite
cargo xtask fmt --fix    # format (rustfmt is canonical)
cargo xtask validate     # P9 dynamic validation
cargo xtask verus all    # build Verus and machine-check every model
cargo xtask --help       # every task
```

## Design and decisions

- Full design: [`Omoplata_design_doc.md`](Omoplata_design_doc.md).
- Architecture decision records: [`docs/adr/`](docs/adr/README.md) (ADR-0001 is
  the design document itself, the seed decision).
