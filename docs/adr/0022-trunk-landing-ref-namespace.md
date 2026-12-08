# ADR-0022: Trunk lands in its own ref namespace

**Status:** accepted. Fixes issue #50.

## Context

ADR-0009 gave every named queue its landings at `public/<queue>/<change>`
and kept trunk's original shape, `public/<change>`. A reader decided who owns
a `public/…` ref by its first segment: a registered queue's name meant that
queue, anything else meant trunk.

Change ids may contain `/` (`ws/agent-2` is the common case), so the two
shapes overlap. A trunk landing of a change named `release/evil` wrote
`public/release/evil`, and every reader took it as a `release` landing:
`landed(release)`, the support base `omo land --queue release` reconciles
from, the git bridge, and `omo backport`. The first real landing on
`release`, including one on an `--attested` queue (ADR-0018), could then
start from content nobody reviewed for `release`. A push through
`sync::respond` reached the same state, because `release/evil` is a legal
change id. ADR-0018's reserved-prefix check does not catch it: the collision
is derived from two legal names, not one bad one.

Refusing such change ids at land and push time was the cheaper option, but a
queue registered later would still capture refs that were already written.

## Decision

1. **Every queue lands at `public/<queue>/<change>`, trunk included.**
   `queue_ref("trunk", c)` is now `public/trunk/c`. The rules live in one
   module, `omoplata_work::landed_ref`. Every reader goes through it
   (`parse_landed_ref`, `landed_on`, `find_landing`): the revset context,
   `materialize_queue_base`, `find_landed` (backport), `omo switch`, and the
   git bridge.

2. **Old refs still load.** `public/<rest>` reads as trunk's change `<rest>`
   unless its first segment is `trunk` or a registered queue. When a change
   has both shapes (it was landed again after upgrading), the current ref wins
   and the old one is ignored as stale. Nothing is rewritten in bulk: a
   repository keeps working, and refs move to the new shape as changes land
   again.

3. **Registering a queue migrates the refs it would capture.** `omo queue
   add <q>` moves every old-shape trunk ref `public/<q>/<rest>` to
   `public/trunk/<q>/<rest>` before it writes the registry. This happens in
   one critical section under the repository lock, op log first. It prints
   each move. Moves are recorded with the note `migrate legacy trunk
   landing …`, and the git bridge does not count them as landings. After the
   move, registering `q` changes the owner of no ref, so the new queue starts
   empty.

4. **Queue names are one ref segment.** `QueueRegistry::add` refuses an empty
   name, `.`, `..`, and names containing `/`, `\`, whitespace or control
   characters (`WorkError::InvalidQueueName`). A `/` in a queue name would make
   the new shape ambiguous again.

The properties are machine-checked in `verus/omoplata_landed_ref_model.rs`:

| | Property |
|---|---|
| N1 | A queue's landing ref parses back to that queue and change. |
| N2 | A trunk landing is trunk's whatever the change id and the registry are; a trunk change `<q>/x` is never `q`'s. |
| N3 | Registering or removing other queues never changes a current-layout ref's owner. |
| N4 | `queue_ref` is injective in `(queue, change)`. |
| N5 | An old trunk ref that cannot be a queue's still reads as that trunk change. |
| N6 | After the registration migration, registering the queue preserves every owner and adds no landing to the new queue. |
| N7 | A trunk lookup returns a ref that parses as that trunk change, never a queue's. |

Unit and property tests in `landed_ref.rs` check the shipping code against
the same properties. Two CLI tests in `tests/hosted_remote.rs` cover the push
path through `sync::respond` and the migration of an old-shape ref.

## Migration notes

* **No action is needed.** Existing repositories load their trunk landings
  unchanged.
* **Ref names change for new trunk landings.** Scripts that match
  `public/<change>` should match `public/trunk/<change>`, or read
  `landed(trunk)` through `omo revset`. Fetched remotes show
  `remotes/<r>/public/trunk/…` once the remote lands with this version.
  `omo switch <remote>/<change>` tries both shapes.
* **One known reading change.** An old trunk landing of a change whose own id
  begins with `trunk/` (for example `trunk/x`, written as `public/trunk/x`)
  now reads as trunk's change `x`. Its content still counts for trunk, but
  `omo backport trunk/x` no longer finds it. Land it again to write the new
  ref.
* **Old refs that were already ambiguous stay ambiguous.** A ref
  `public/<q>/<x>` written while `q` was already registered could be `q`'s
  landing of `x` or trunk's landing of `<q>/<x>`. It keeps reading as `q`'s,
  as before. New landings can no longer create such a ref.
