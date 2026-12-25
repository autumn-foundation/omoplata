# Developing omoplata in omoplata

Changes to this repository are made in `omo` workspaces and reach GitHub as pull
request branches (ADR-0037). GitHub's `main` decides what lands, and omo's `trunk`
mirrors it. Do not run `omo land` here: `trunk` would no longer follow `main`.

The git clone is only used to fetch, publish and push. Edit in the workspace.

## Start

From the git clone, with `STORE` and the workspace outside it:

```sh
cargo build --release -p omoplata-cli        # or a binary from the `edge` release
mkdir -p ~/omo && cp target/release/omo ~/omo/omo
export PATH=~/omo:$PATH STORE=~/omo/store

git switch --detach                          # publish refuses a checked-out branch
git fetch --prune origin
omo init $STORE
omo git import . --trunk origin/main --repo $STORE
omo workspace add <name> ~/omo/<name> --from trunk --repo $STORE
```

Use a copy of the binary, as above, so that a broken build does not take away the
tool you are fixing it with.

## Work

In `~/omo/<name>`:

```sh
export CARGO_TARGET_DIR=<clone>/target       # keep the build cache
omo status $STORE                            # what changed
omo stack --repo $STORE                      # record a snapshot
cargo xtask ci
cargo xtask dogfood --git <clone>            # a workspace has no .git
```

Use `omo new`, `omo absorb` and `omo split` for work that should be more than one pull
request. Several agents on one machine share the store, each with a workspace.

## Publish

From the clone:

```sh
omo git publish . -b <branch> --workspace <name> -m "<title>" --repo $STORE
git push origin <branch>
```

Then open the pull request against `main`. After review, edit in the workspace and run
the same two commands: the branch gets another commit.

| What happened | What to do |
|---|---|
| `main` moved | `git fetch --prune origin`, `omo git import . --trunk origin/main --repo $STORE`, publish again |
| publish exits 1, a conflict | `omo update --repo $STORE`, resolve in the workspace, publish again |
| someone pushed to the branch | `git fetch origin`, `omo git pull . -b <branch> --repo $STORE`, publish again |
| a new container continues a branch | do the steps under Start, then `omo git pull . -b <branch> --repo $STORE` |
| the pull request was merged | fetch and import, `git branch -D <branch>`, add a new workspace |

## Trial numbers

omo records merges and checks in `$STORE/.omoplata/stats.jsonl` (ADR-0036), and every
publish checks the commit it wrote. Before you push, look for damage as well:

```sh
omo verify --git . --repo $STORE
```

The journal is lost with the container. Before you finish, copy it to a place that stays,
under the name of the branch; `omo stats --also <file>` adds such copies up.

## When something is wrong

If `omo` gets something wrong, say so in an issue and keep the store: `omo op log` and
the objects show what happened. Then finish the work in git.
