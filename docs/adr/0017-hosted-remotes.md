# ADR-0017: Hosted remotes — https URLs with a path, and the landing server as a library

**Status:** accepted. Amends the transport section of
[ADR-0010](0010-distributed-omoplata.md).

## Context

ADR-0010 made a remote repository the **landing authority** and shipped a
networked transport: `omo serve` exposes one repository at the root of a
plain-HTTP socket, and `omo fetch` / `omo push` speak to it at
`http://host:port`. TLS was left to a fronting proxy, and the client
deliberately parsed only `host:port`, dropping any path.

That is enough for a team running one daemon per repository on a trusted
network. It is not enough for a **forge** that hosts many repositories behind
one HTTPS endpoint (the first one is [vertere](https://github.com/wheelhorsedev/vertere),
an agent-native forge in the Autumn ecosystem):

1. The client cannot reach `https://` at all, and cannot address a
   repository under a path such as `https://forge/omo/acme/app`.
2. The server half of the protocol (refs, objects, and the push that lands
   through the repository's own queue policy) lives inside the `omo` binary,
   so a forge would have to re-implement the landing authority, which is
   exactly the logic that must not be duplicated.

## Decision

### 1. Networked remotes are base URLs

A remote is networked when it starts with `http://` or `https://`
(`sync::remote_base`). The whole URL, minus a trailing `/`, is the **base**;
protocol paths are appended to it: `{base}/refs`, `{base}/object/<id>`,
`{base}/push`. `http://host:port` (an `omo serve` daemon) keeps working
unchanged, since its base has no path. URLs with a query or fragment are
refused, so a token can't be passed in a URL by mistake.

### 2. The client uses a real HTTP stack, with TLS

The hand-rolled `std::net` client is replaced by `ureq` 3 (rustls). This
reverses ADR-0010's "no crypto stack" posture **for the client only**: a
remote over the internet needs TLS, and a hand-rolled TLS client is not an
option. `omo serve` keeps its dependency-free plain-HTTP server, with TLS
still terminated in front of it. Non-2xx statuses remain protocol answers
(a 404 for a missing object, a 401 for a bad token), not transport errors.

Auth is unchanged: `Authorization: Bearer <token>` from `omo remote add
--token` or `OMO_TOKEN`. For a forge the token is whatever the forge issues
(for vertere, a personal access token).

### 3. The landing authority is a library function

`omoplata-cli` is now a library (`omoplata_cli`) plus a thin `omo` binary.
`omoplata_cli::sync::respond(repo_path, method, path, body) -> Reply` answers
one protocol request against a repository with no socket and no
authentication. `omo serve` calls it after its own bearer-token check; a forge
calls it after its own access checks, with `path` relative to where it mounts
the repository. A push lands through the hosted repository's queue policy,
under its lock, exactly as it does through `omo serve`.

## Consequences

- `omo remote add origin https://forge.example/omo/acme/app --token <pat>`
  works, and `omo fetch` / `omo push` against it land through the hosted
  repository's own policy.
- A forge depends on `omoplata-cli` as a library to host repositories. The
  CLI's other modules come with it. Splitting the landing authority into its
  own crate is the natural next step if that weight matters.
- The `omo` binary gains `ureq` and rustls. Builds that need a dependency-free
  client can still reach `omo serve` over a local path.

## Verification

- `tests/hosted_remote.rs`: a stand-in forge mounts a repository at
  `/omo/acme/app`, checks its own token, and delegates to `sync::respond`.
  The real `omo` binary pushes (landing through the hosted policy) and fetches
  through that path, and is refused without the token.
- The existing `omo serve` tests (`tests/cli.rs`) run unchanged over the new
  client.
- `remote_base` unit tests cover http and https bases, trailing slashes,
  ports, local paths, and refused URL forms.
