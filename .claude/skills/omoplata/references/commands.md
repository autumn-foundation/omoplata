# `omo` command reference

Exhaustive command list, flags, and exit-code semantics. Read this when the
SKILL.md playbook does not cover a flag or edge case you need. Commands that
operate on a repository take `--repo DIR` (default: current directory);
`init`/`status` take a positional path instead.

## Exit-code convention

`omo` returns:

- **0** — success / clean result.
- **1** — an honest first-class conflict (`merge`, `merge-file`, `rebase`): the
  output carries `<<<<<<<` markers and the structured conflict is the source of
  truth.
- **2** — either (a) a **carried conflict value** state (`merge-file`,
  `conflicts`: a *landable* result that carries unresolved values from the
  inputs), or (b) any **hard error** (bad args, refused landing, missing object).
  These share the code — disambiguate by reading `stderr`.

Merged/derived text goes to **stdout**; summaries, kernel verdicts, and gate
outcomes go to **stderr**.

## Repository and objects

| Command | What it does |
|---|---|
| `omo init [path]` | Create a repository (a `.omoplata/` control dir). |
| `omo status [path] [--workspace WS] [--queue Q]` | List what each workspace added (`A`), modified (`M`) or deleted (`D`) against its landing base, snapshotted or not. Takes the repo positionally, not as `--repo`. Records nothing in the op log. |
| `omo hash [--repo DIR] <path>` | Store a file as a blob, print its `sha256:` id (`-` = stdin). |
| `omo cat [--repo DIR] <id>` | Print a stored object: blob bytes or a tree listing. Ids need the `sha256:` prefix. |

## Workspaces and changes (§5.9)

| Command | What it does |
|---|---|
| `omo workspace add <name> <dir> [--repo DIR]` | Register a working directory + mint its change `ws/<name>`. Creates the dir if absent. |
| `omo workspace list [--repo DIR]` | List workspaces: `name  <dir>  change=<id>  tip=<commit>`. |
| `omo workspace remove <name> [--repo DIR]` | Unregister a workspace (op-log history is kept). |
| `omo diff [--workspace WS] [--queue Q] [--repo DIR]` | Line diffs of the same changes `omo status` lists. |
| `omo stack [--workspace WS] [--repo DIR]` | **Auto-snapshots** a dirty working copy into a tree commit (P4) rebases the changes above the edited one, and lists the stack, top first, with `@` on the current change (ADR-0035). Files a `.gitignore` in the workspace excludes are left out unless the change already tracks them, and `omo switch` leaves them on disk. |
| `omo switch <target> [--workspace WS] [--force] [--repo DIR]` | Repoint a workspace at another change — a teammate's workspace (`ws/<name>` or bare `<name>`), a change id, a landed change, or a fetched remote change (`<remote>/<change>`) — and materialize its live tip into the working dir. Reads shared refs, so it also pulls in whatever landed since; refuses to clobber uncommitted edits unless `--force`. |
| `omo remote add <name> <target> [--token T] [--repo DIR]` | Register another omoplata repo as a named remote (ADR-0010): a filesystem path (local-path transport) or an `http://host:port` URL of an `omo serve` daemon. `--token` supplies the bearer token for an authenticated daemon (else the client falls back to `OMO_TOKEN`). `omo remote list` / `omo remote remove <name>` manage them. |
| `omo fetch <remote> [--repo DIR]` | Replicate a remote's landed (`public/*`) state into local `remotes/<name>/*` refs (copies the object closure; idempotent). Then `omo switch <name>/<change>` drops onto a teammate's remote-landed work — no git import/export. Private `ws/*` refs are not fetched; land to share. |
| `omo push <remote> <id> [--queue Q] [--repo DIR]` | Land a local submission on a remote through *its* policy (ADR-0010 — the remote is the landing authority). Replicates the submission's content (over a path or `http://` to an `omo serve` daemon), then runs the remote's approval/carried/validator/disjointness gates against the remote's landed state and lands under its lock, or refuses. The remote re-validates; it does not trust the client. Default queue `trunk`. |
| `omo serve [--addr A] [--token T] [--repo DIR]` | Serve a repository as a networked landing authority over HTTP (ADR-0010): clients `omo fetch http://<addr>` and `omo push http://<addr> <id>`. `--token` (or `OMO_TOKEN`) requires `Authorization: Bearer <T>` on every request and answers `401` otherwise; without it the server is open (loopback / trusted network). TLS is terminated at a fronting proxy/tunnel, not built in — a token on a bare HTTP hop only makes sense behind one. `--addr 127.0.0.1:0` picks a free port (printed on startup). Runs until interrupted. |
| `omo reconcile <id...> [--queue Q] [--repo DIR]` | Reconcile *without* landing: fold submissions into one merged tree against a queue's landed base, carrying same-definition conflicts as **values** (§5.4) rather than refusing (git rejects a non-fast-forward; omoplata merges), and write a `reconciled/<queue>` head to `omo switch` onto. `omo land`/`omo push` do this automatically in the landing transaction; use `reconcile` only to preview or build a merged trunk without landing. Exit 0 clean, 3 carrying values, 2 error; `--json` for scripts; strict queue refuses. ADR-0010 Phase 3. |
| `omo new [name] [--workspace WS] [--repo DIR]` | Start a change on top of the current one (default id `ws/<ws>.<n>`). Snapshots first; files stay as they are. |
| `omo update [--workspace WS] [--queue Q] [--repo DIR]` | Replay the stack onto the queue as it is now (after others landed, or after `omo git import` of a newer main). Exit 3 if a change newly carries conflict values; the files show them. Refuses a landed change. |
| `omo absorb [change...] [--all] [--workspace WS] [--queue Q] [--repo DIR]` | Move edits made since the last snapshot (`--all`: every edit in the current change) into the change below that last touched the definition, or wrote the lines around them. Prints `absorbed into …` and `left in …: <reason>` per edit. Never changes files on disk. |
| `omo reorder <index> [--workspace WS] [--queue Q] [--repo DIR]` | Swap changes `index` and `index + 1` (0 is the bottom). Exit 3 if a change newly carries conflict values. |
| `omo split <path...> [--change C] [--name N] [--workspace WS] [--queue Q] [--repo DIR]` | Keep the edits to the paths; move the rest into a new change on top. |
| `omo fold [change] [--workspace WS] [--repo DIR]` | Merge a change into the one below, which keeps its id. |
| `omo log [change] [--workspace WS] [--queue Q] [-n N] [--repo DIR]` | The stack and the queue's landings, or one change's revisions. |
| `omo show [change[@seq]] [--workspace WS] [--queue Q] [--repo DIR]` | One change's state and its edits against the change below it. |

Workspaces share one object store, op log, and refs. Concurrent `omo` processes
serialize on an advisory `flock` and write the op log atomically (ADR-0008), so
many agents can drive one repo safely.

## Submissions, approvals, landing, queues (§5.10, ADR-0009)

| Command | What it does |
|---|---|
| `omo submit <id> --title <t> <change...> [--author A] [--pending] [--repo DIR]` | Create a submission over change IDs. Auto-approves unless `--pending`. |
| `omo approve <id> [--by NAME] [--repo DIR]` | Record NAME's approval. Approvals accumulate, one per distinct reviewer; approving twice counts once (ADR-0015). |
| `omo land <id>... [--queue NAME] [--json] [--repo DIR]` | Land one or more submissions through a queue (default `trunk`), transitioning `Draft → Public`. Multiple ids = a **Tier-0 batch**. Exits 0 even when the queue now carries values; `--json` reports `.reconciled.carried` and `.reconciled.deleted_files`. |
| `omo backport <id> --to <queue> [--repo DIR]` | Land an already-landed submission into a second queue, carrying approval forward under an *identity* certificate (content unchanged) or a *commutation* certificate (moved, but every changed definition matches the source queue's landed history); an invented, unreviewed definition refuses pending re-review. |
| `omo queue add <name> [--validate CMD] [--allow-carried] [--no-approval] [--min-approvals N] [--reviewer NAME]... [--exclude-author] [--description D] [--repo DIR]` | Register a landing queue with its policy. Registered queues default strict (approval required, carried conflicts refused). `--min-approvals N` needs N distinct reviewers, `--reviewer` names someone who must approve, `--exclude-author` stops self-approval from counting (ADR-0015). |
| `omo queue list [--repo DIR]` | List queues (including implicit `trunk`) with their policies. |
| `omo queue remove <name> [--repo DIR]` | Remove a queue (landed refs are kept). |

### Landing gate order (all checked before any state changes)

1. **Approval** — required unless the queue policy waives it (`--no-approval`);
   the queue's threshold, named reviewers and author exclusion apply (ADR-0015).
2. **Carried conflict values** — a strict queue refuses content still carrying
   §5.4 values; `trunk` (and `--allow-carried` queues) accept them.
3. **P9 validation** — if the queue has `--validate CMD`, the submission's
   materialized content is checked and only a pass lands. `{}` in `CMD` is
   replaced with the content directory (appended if absent).

A refused landing (any gate) mutates nothing and exits 2 with an explanatory
`stderr`.

### Batch landing (definition-granular Tier-0)

`omo land a b c` lands the submissions in one locked transaction and
**auto-reconciles** them against the queue's pre-land base (ADR-0010 Phase 3):
the merged trunk (`reconciled/<queue>`) advances in the same transaction. Two
agents editing different definitions of one file both land and both survive;
*line-disjoint* edits to one definition merge structurally; an *incompatible*
same-definition pair rides through as a conflict value (§5.4) on a permissive
queue and is refused on a strict one (release lines stay clean). This is sharper
than the old definition-support batch check, which refused any pair touching a
shared definition — support granularity still describes the *disjoint* case
(`impl`/`mod`/`trait` containers compare by their shell, so different methods on
one `impl` are disjoint), but a shared definition is now merged, not refused.

### Per-queue refs

Every queue, trunk included, writes `public/<queue>/<change>` (ADR-0022), so a
trunk landing is `public/trunk/<change>`. Repositories from before ADR-0022 may
still hold trunk refs as `public/<change>`; those keep reading as trunk's. The same change can therefore land in several queues
(the backport story) without forking identity.

## Merge, kernel, conflicts

| Command | What it does |
|---|---|
| `omo diff <base> <target>` | Line diff turning `base` into `target`. |
| `omo merge <base> <left> <right>` | Three-way **line** merge; conflicts render as markers, exit 1. |
| `omo merge-file <base> <left> <right> [--validate CMD]` | Tier-2 driver merge by extension (`.rs` → structural, `.md` → by table row, list item and section). Clean proposals pass the kernel's admission gate (merge certificate, else the kernel's witnessed line merge, else the kernel's own clean line merge); otherwise it downgrades to a conflict. `land`/`push`/`reconcile` use the same gate. Exit 0 clean+admitted, 1 conflict/downgrade, 3 carried-forward, 2 error. `--validate` demotes a build/test failure to a semantic conflict (P9). |
| `omo admit <base> <left> <right>` | Run the trusted kernel directly (no proposer): admitted merge with a commutation witness (exit 0), or first-class conflict (exit non-zero). |
| `omo conflicts [<file>] [--repo DIR] [--queue Q] [--json]` | List conflict values, each pinned to its definition: in a working file, or with `--repo`/`--queue` in the landed `reconciled/<queue>` heads. Exit 0 none, 3 some, 2 error. |
| `omo resolve list [--queue Q] [--json]` | Every carried value in the landed heads (same as `omo conflicts --repo`). |
| `omo resolve show <file> [--def D \| --index N] [--queue Q] [--json]` | Base / onto (landed mainline) / mine (incoming change) for one value. |
| `omo resolve apply <file> [--def D \| --index N] (--take onto\|mine \| --with FILE) [--allow-delete] [--pending] [--by WHO] [--queue Q] [--json]` | Splice the resolution, record a `resolve` op, land `resolve/<queue>/<seq>` through the queue, verify from a fresh materialization. |
| `omo rebase <base> <mine> <onto>` | Replay `mine` onto `onto`; overlaps carried as conflict values (never fails). |
| `omo autorebase <base> <mine> <onto> [--change C] [--repo DIR]` | Auto-rebase through the change graph + op log (records supersession + a Rebase op). |

The definition-level driver is **Rust-only**; definition-granularity behavior
(clean disjoint merges, member recursion, batch disjointness) applies to `.rs`.

## Definitions and identity

| Command | What it does |
|---|---|
| `omo defs <file.rs>` | List a file's Rust definitions as `<kind> <path> (lines A-B)`, source order. |
| `omo track <old.rs> <new.rs>` | Report definition identity across two versions: added / deleted / renamed / modified / unchanged. |

## History, refs, revsets (§5.6, §5.8)

| Command | What it does |
|---|---|
| `omo ref set <name> <commit> [--repo DIR]` | Point a ref at a commit (appends a `SetRef` op). |
| `omo ref list [--repo DIR]` | List refs as `name commit`. |
| `omo op log [--repo DIR]` | Print the bi-temporal op log, newest first. |
| `omo op undo [--to SEQ] [--repo DIR]` | Undo the last step (everything one command recorded), or everything after op `SEQ`, and record that as new ops. Workspace files follow; edits not in a snapshot are kept, or the undo is refused. |
| `omo revset <expr> [--repo DIR]` | Evaluate a revset over refs. |

### Revset language

Set algebra over commits: `a & b` (intersection), `a | b` (union), `~a`
(complement), parentheses. `~` binds tightest, then `&`, then `|`.

Atoms and functions:

- a bare ref name (`main`), or `id:<hex>` for a specific commit
- `all()`, `heads()`, `draft()`, `public()`
- `landed(<queue>)` — commits landed in a queue; bare `landed()` means `trunk`.
  A `public/<q>/<change>` ref belongs to queue `q` (`public/trunk/…` to trunk); an
  old-shape `public/<change>` ref counts for trunk unless its first segment is
  `trunk` or a registered queue (ADR-0022).

Canonical query — **what needs backporting from trunk to a release line**:

```sh
omo revset 'landed(trunk) & ~landed(release-1.2)'
```

## Semantic layer (§5.7)

| Command | What it does |
|---|---|
| `omo dup [--queue Q] [--threshold T] [--real-embeddings] [--repo DIR]` | Flag work that two workspaces are both doing: compares the Rust definitions each one newly wrote, not what it only edited, moved or took over with `--from` (ADR-0038). |
| `omo dup <files...> [--threshold T] [--real-embeddings]` | Flag similar definitions among everything in the given Rust files. |
| `omo similar <query> <files...> [--real-embeddings]` | Rank definitions across the given Rust files by similarity to `<query>`, printing the top-k as `<score> <file>:<def>`. |

Default embeddings are a deterministic offline hashing stand-in; `--real-embeddings`
(needs `--features fastembed` at build) uses `all-MiniLM-L6-v2` — pass a lower
`--threshold` (~0.5) with it, since real-model similarities run lower than
lexical overlap.

## Git interop (§3 P8, I9)

`omo git <subcommand>` — the round-trip gate (`export(import(x)) == x`) and
import. Fetch works over local `file://`/path transport with full packfile/delta
decoding. Networked (http/ssh) transports are not implemented; use `git push`.

| Command | What it does |
|---------|--------------|
| `omo git import <git-dir> [--trunk REF] [--merge]` | Import history and seed or fast-forward `trunk` from `REF` (`HEAD`, a branch, or `origin/main`). |
| `omo git publish <git-dir> [change...] -b BRANCH [-m MSG] [--author A] [--workspace WS]` | Write changes that have not landed as a commit on `BRANCH`, on top of the main that trunk was imported from (ADR-0037). Default: the workspace's current change. Exit 1: conflicts with main, nothing written, run `omo update`. Exit 2 "content that omo does not hold": run `omo git pull`. |
| `omo git pull <git-dir> -b BRANCH [--workspace WS]` | Merge what others committed to `BRANCH` into the workspace's change, or continue a branch from another omo repository. Exit 3 if it now carries conflict values. Exit 2 "publishing would then undo": `omo switch` to the topmost change on the branch, or the one with the edit, and pull there. |
| `omo git bridge <git-dir> [--queue Q] [--branch B]` | Write what *landed* on a queue as git commits. |
