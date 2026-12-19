# `iroh-live-relay` reference

`iroh-live-relay` is the media relay server. It serves broadcasts to iroh
nodes over iroh, to browsers over WebTransport, and to native moq clients
over QUIC.
[iroh relays and media relays](../concepts/relays.md) explains what a media
relay does, and [Run a media relay](../guides/run-relay.md) how to deploy one.

```text
cargo run -p iroh-live-relay -- [FLAGS]
```

The media relay needs an access setting to start: `--auth-open`, or a
setting of a private relay such as `--auth-key`, `--rcan-principal` or
`--auth-public-subscribe`. Without one it exits with an error that names
them, as moq-relay does without an auth setting.

On start, the media relay prints its endpoint id, its access mode, any
warnings about it, and the addresses it listens at:

```text
iroh endpoint: <ENDPOINT_ID>
access: open; every session reads everything, unidentified clients publish under anon/ and identified (iroh) clients at their spots
warning: access is open: anyone who reaches the relay reads every broadcast on it; ...
http port: 4443
iroh-live relay listening at http://localhost:4443
  WebTransport on UDP 4443; the page above connects to it for you
  needs a browser with WebTransport: Chromium, or Firefox 153+
```

The first SIGINT or SIGTERM drains every session, iroh clients' too, with a GOAWAY, closes those still open after `--drain-timeout`, and a
second signal ends the media relay at once.

## Flags

| Flag | Default | Description |
|---|---|---|
| `--bind <ADDR>` | `[::]:4443` | WebTransport bind address, over UDP. With port 0, the media relay picks a port that is free over both UDP and TCP, so the web viewer can share it |
| `--http-bind <ADDR>` | the address `--bind` bound, over TCP | HTTP bind address for the web viewer. The page connects to its own origin, so another port needs `?url=` |
| `--auth-open` | off | Opens the media relay: anyone who reaches it reads every broadcast, see [Open](#open) |
| `--auth-key <PATH>` | none | Verifies JWTs from both kinds of client with the keys in this file, a JWK or a JWK set as `moq auth` writes them |
| `--rcan-principal <KEY>` | none | Accepts rcan capability chains that this key issued, from iroh clients. Repeatable |
| `--auth-public-publish <PREFIX>` | none | Lets sessions without a token publish under these prefixes |
| `--auth-public-subscribe <PREFIX>` | none | Lets sessions without a token subscribe under these prefixes |
| `--auth-own-paths <WHO>` | `none` | Lets these iroh clients also publish at their spots: `none` or `everyone`, see [Private](#private) |
| `--peer-area <PATTERN>` | none | Declares another peer area beside `live/{peer}` and `rooms/{group}/{peer}`, such as `fleet/{peer}` or `events/{group}/{peer}`, see [Access](#access). Repeatable |
| `--max-session <DURATION>` | `24h` | Bounds how long a session admitted with a token lasts |
| `--max-token-lifetime <DURATION>` | `30d` | Refuses JWTs and chains that stay valid for longer, from when they are presented. `never` accepts any lifetime, and tokens that never expire |
| `--drain-timeout <DURATION>` | `10s` | Bounds how long a session stays after its GOAWAY, at shutdown or when asked to reconnect |
| `--auth-open-pulls` | off | Lets any session that may read a ticket's path make the media relay pull it, see [Pulls](#pulls) |
| `-h`, `--help` | | Prints the flags |

The prefix flags take a comma-separated list, such as `anon,demo`. A prefix
covers its path and every path beneath it, and the empty prefix `""` covers
every path. A wildcard such as `anon/**` is refused. Every `--auth-*` and
`--rcan-*` flag makes the media relay private, except `--auth-open`, the
duration flags and `--auth-own-paths none`.

TLS certificates are self-signed and generated at startup. There is no ACME.

## Access

The media relay tells two kinds of client apart:

- An *identified* client proved its endpoint key in the handshake. Today
  that is an iroh node over iroh, which the media relay knows by its
  endpoint id.
- An *unidentified* client reaches the media relay over TLS through
  moq-relay, and is known only by the bearer token it presents, if any: a
  browser over WebTransport, or a native moq client such as OBS or the
  `moq` CLI over QUIC.

Credentials come in two kinds as well. A *key-bound* credential, an rcan
chain, names the key that may present it, so only an identified client can
use one. A *bearer* credential, a JWT, works for whoever holds it, and
either kind of client can present one.

The media relay declares the *peer areas* `live/{peer}` and
`rooms/{group}/{peer}`, and each `--peer-area`, as a node does (see
[Paths and tickets](../concepts/paths.md#peer-areas-and-spots)). An iroh
client's *spot* in `live` is `live/<id>/...`, and in a room
`rooms/<room id>/<id>/...` (see [Rooms](#rooms)). In either access mode,
whatever a token grants, an iroh client publishes in a peer area only at its
spot, and an unidentified client, which has no spot, not at all. A publish
grant of an area's root, such as `live`, keeps the client's spot there. A
grant is a set of prefixes and cannot say "everything except `live/`", so a
publish grant above a peer area, such as `""` or `rooms`, is refused rather
than narrowed. A token that should also publish elsewhere names those
prefixes, such as `studio`.

### Open

With `--auth-open` the media relay is open, and verifies no tokens:

- An iroh client reads the whole media relay and publishes at its spots in
  the ungrouped peer areas, `live/<id>/` by default.
- An unidentified client reads the whole media relay and publishes under `anon/`, which
  keeps it out of `live/` and `rooms/`. An open media relay refuses to start
  with a `--peer-area` at or beneath `anon/`.

Anyone who reaches an open media relay reads every broadcast on it, so it
suits local and development use. The media relay warns at every start that
it is open.

### Private

With any other `--auth-*` or `--rcan-*` setting the media relay is private:

- A session with a valid token gets what the token grants, and nothing more,
  except that it publishes under `live/` only at its
  [spot](#access), and under `rooms/` only at its spot in a room the token
  names. A token that publishes above a peer area is refused. A token that does not
  verify is refused, and so is one the media relay has no key or principal
  for, a SETUP token of another kind, and one that is not UTF-8. A new session that presents a credential never falls back
  to the public area, so a client that expects its token to be checked never
  ends up anonymous.
- An iroh client's token grants what it names, whatever path the client
  dialed. The dialed path only admits or refuses: a token that grants
  nothing there is refused. So a node that attaches the media relay at
  `iroh://<relay>/rooms/abc` with a token that publishes `live` publishes its
  `Granted` publications at its `live/<id>/` spot and reads every path the
  token names, not only `rooms/abc`. An unidentified client's token is
  read at the path it dialed, as moq-relay reads it, so the same token
  dialed at `/rooms/abc` from a browser reaches `rooms/abc` only. To keep a
  client to one room, issue a token that names the room.
- A session without any credential gets exactly the `--auth-public-*`
  prefixes, rooted at `/`, for both kinds of client alike. Without
  prefixes it is refused.
- `--auth-own-paths everyone` adds an iroh client's spots in the ungrouped
  peer areas for every iroh client, with a token or without. Anyone can make a new endpoint id,
  so then anyone may publish.
- A session admitted with a token lasts at most `--max-session`. At that
  bound the media relay sends an iroh client a GOAWAY, and the client dials
  a new session with its token while the old one serves for up to
  `--drain-timeout`. The client sees no refusal. An unidentified client gets no GOAWAY: moq-relay
  closes its session as expired, and the viewer dials again. The bound runs
  from the session's first admission, so a fresh token an unidentified client presents
  in band does not extend it. When an iroh client's token expires first, the
  media relay sends a GOAWAY too: a client that renewed its token moves to a
  new session with it, and one that did not is refused as expired when it
  dials again. An unidentified client's session closes as expired.
- A token valid for longer than `--max-token-lifetime` is refused, and so is
  a token without an expiry. The bound holds for every link of a chain,
  since each holder can delegate until its own link expires: a chain with a
  link that never expires, or outlives the bound, is refused even when a
  later link is short. Its session ends with the earliest link.
  `--max-token-lifetime never` accepts them all.

A private media relay with public prefixes has a *public area*. For example,
`--auth-key public.jwk --auth-public-subscribe demo` lets anyone watch
`demo/`, and only token holders read the rest.
The startup line names the public prefixes, and the media relay warns when
the public area reads every path or reaches `live/` or `rooms/`.

The media relay refuses to start when the flags are missing or contradict
each other:

- No access setting at all.
- `--auth-open` with any setting of a private media relay.

- A public publish prefix that reaches `live/<id>/...` or `rooms/`,
  such as `live`, `rooms` or `""`. Viewers could not tell an anonymous
  publisher there from the real one. Use `--auth-public-subscribe` for
  read-only access.
- An empty prefix next to others in a public prefix list, such as the
  trailing comma of `--auth-public-subscribe demo,`. The empty prefix covers
  every path, so pass it alone, as `''`, if that is meant.
- A private media relay that would admit no reader: no key, no principal, no
  public subscribe prefix.
- A `--max-session` under a second, or a zero `--max-token-lifetime`.
- An `--rcan-principal` that is the media relay's own endpoint id. Its
  secret key sits in the relay's data directory, so anyone who reads that
  directory, from a backup or a shared volume, could mint any chain.

### Rooms

Each room runs on a peer group at `rooms/<room id>`, and a member that
attaches the media relay with `MediaRelayConfig::with_trusted_prefix(root)` for the
room's root, `rooms/<room id>` (`RoomId::prefix`), sends its room broadcasts
there, so the media relay fans them out to large rooms. A member publishes in
a room only with a token that names the room: a JWT that publishes
`rooms/<room id>`, or an rcan chain with `write` on `moq/rooms/<room id>/`.
The media relay cuts that grant to `rooms/<room id>/<the client's id>`. A
token for `rooms` or `""` lies above every room and is refused, whatever path
the client dials, and an unidentified client publishes nothing under
`rooms/`. Members
trust the media relay with the room on that ground: every client publishes
in it only at its own spot, so no client can pose as a member to a node that
trusts the relay with the room. A relay that declared no `rooms/{group}/{peer}`,
such as a plain moq-relay, gives no such ground.

Reads through the media relay are not limited to a room's members: the
media relay does not know who is in a room. Any token, and any
`--auth-public-subscribe` prefix, that covers a room's root reads every
member's broadcasts in it, and one over `rooms` or `""` reads every room.
The operator keeps the reads private: issue subscribe grants for a room only
to its members, keep their lifetimes short, and grant no public or broader
read prefix that overlaps `rooms/`. A member removed from a room keeps
reading through the media relay until its token expires or is revoked.

A node that attaches the media relay as trusted sends its room broadcasts
there even in `MediaRelayMode::PublishOnly`. It offers a peer group's
publications only to the media relays it trusts under that peer group's
root, so a media relay trusted with one room never receives the node's other
rooms. Under a trust of all of `rooms`, the media relay's per-room publish
grant alone keeps the other rooms off it.

An open media relay and `--auth-own-paths everyone` grant only the own
paths a rule can list, which leaves every room out, and an open media
relay verifies no tokens, so it carries no room broadcasts. A pull never
claims a room path either.

### Which verifier decides a token

An unidentified client's JWT is verified with the keys of `--auth-key`, the
same keys an iroh client's JWT is. An unidentified client cannot present an
rcan chain, since it has no key to bind one to. An iroh client's
JWT goes to the keys of `--auth-key`, and its chain (`rcan2:...`) to the
`--rcan-principal` keys. The media relay decides an iroh session on the first
token the client added with `MediaRelayConfig::with_token`, and a chain needs an `iroh://` relay
link.

An iroh client's JWT that caps a rate, `{"path": [...], "rate": bps}`, is
refused: the media relay does not enforce rate caps on iroh sessions, and
dropping the cap would grant more than the token states. An unidentified
client's JWT keeps its rate caps, which moq-relay enforces. Both kinds of
client present a token the same ways: as `?jwt=<token>` or `?token=<token>`
in the URL, or as a SETUP token. A session that presents two different
tokens, a SETUP token of another kind, or one that is not UTF-8, is refused,
whatever its client.

### Key changes

The media relay reads the key file again when it changes, and checks it once
a second. A new session sees the change from that check on, and every live
iroh session is decided again:

- A session whose token no longer verifies closes as unauthorized.
- A session whose token still verifies but now grants less gets the
  narrower grant at once, with no GOAWAY. One whose grant now reaches further
  gets a GOAWAY: the client's new session gets the new grant, and the old one
  serves its old grant until then, for at most ten seconds.
- A session whose grant stays the same keeps serving until the new
  decision's expiry, or `--max-session` if that comes first. An embedded
  policy that sets an earlier expiry thus ends the session then. A session
  that names a ticket ends with the earlier of its two decisions.
- A session keeps serving while its policy decides it again. A policy that
  does not answer within ten seconds leaves the session as it was, and the
  next change asks again.
- An unidentified client's session is decided again by the same admission steps. One
  the new decision refuses, such as for a token that no longer verifies,
  loses its grant, and moq-relay closes it. One whose grant changed gets the
  new grant in place, since moq-relay applies a changed lease to the live
  session, rather than a GOAWAY. Otherwise it keeps its grant until its
  token or `--max-session` expires.

Both kinds of client verify with the same keys, which the media relay
reads from the file itself, so a JWK and a JWK set are both fine and a
rotation from one to the other needs no restart. A file that is missing,
cannot be read, or does not parse, as it may be for a moment while an
editor rewrites it, refuses new tokens and keeps the live sessions, which
are decided again with the keys last read. Meanwhile a new session with a
JWT is refused as the media relay being unavailable, not as its token being
bad, so a client keeps dialing and gets in once the file is usable again.
A file missing at two checks in a row, a second apart, is gone: it refuses
every JWT and closes the sessions it admitted, of both kinds. To revoke
every token, remove the file or write a set without its keys. To replace
it, write a new file and rename it over the old one, so the media relay
never reads it half-written or misses it.

Principals are fixed for the media relay's lifetime. Removing one takes a
restart.

### Chains

A chain grants what all its links grant together. The media relay reads each
link's capability in the resource form, where the moq path `P` is the
resource `moq/P/`:

| Verbs on `moq/P/` | The client may |
|---|---|
| `read` | subscribe under `P` |
| `write` | publish under `P` |
| `read` and `use` | have the media relay pull a ticket under `P`, see [Pulls](#pulls) |

A resource without the trailing `/`, a resource outside `moq/`, and a range
that is no whole subtree grant nothing here. The chain carries them, and the
media relay ignores them. A chain that grants no path is refused, and a
chain stays valid until its earliest link expires. Every link must name the
chain's principal as the capability's owner: an rcan auto-delegation, which
names none, is refused.

A chain names no media relay. It is valid at every media relay that trusts
its principal, and its path prefixes are its only scope. A principal key
that two media relays trust cannot issue a chain for one of them only: use a
principal per media relay, or paths that only one of them serves.
[Use tokens](../advanced/tokens.md#delegate-with-rcan) shows how to issue
chains, and
[Capability chains](../internals/auth-explained.md#capability-chains) has
the format.

## Embedding

An application can embed the media relay on its own iroh endpoint and
router, with `Relay::bind`, `Relay::mount` and `Relay::run`, and replace the
policy for iroh clients with `Access::set_iroh_policy`. The
[crate docs](https://iroh.live/api/iroh_live_relay/) show both. `Config::default()`
holds the command line's defaults, and `Config::pull_limits` sets the pull
limits, which have no flag. The mounted handler serves iroh clients while the
`Relay` lives: when `run` returns, or its future is dropped, the live iroh
sessions close and new ones are refused, while the router and the
application's other protocols keep running.

## Pulls

A session that names a broadcast ticket as its path asks the media relay to
*pull* it. The media relay then dials the ticket's publisher over iroh, and
serves the broadcast under that name. That makes the media relay dial an
endpoint the client chose and spend its pull limits, so pulling is a right
of its own. The media relay pulls only for:

- a session with a chain that grants `read` and `use` on the ticket's path,
  or
- with `--auth-open-pulls`, a session the media relay admits to read the ticket's
  path. On an open media relay that is every session. On a private one it is
  a token holder, or a session without a token whose public prefixes reach
  the path.

JWT claims cannot tell reading from pulling, so a JWT never pulls without
`--auth-open-pulls`. On a private media relay, `--auth-key` with `--auth-open-pulls`
lets a JWT that reads the ticket's path pull it.

A media relay that verifies no tokens and lacks `--auth-open-pulls` pulls nothing.
A session that names a ticket but may not pull it still reads the ticket's
path, if it may read there. It then gets what the publisher pushed, and waits
for a publisher that has not pushed yet.

An iroh client that names a ticket gets two decisions. It is admitted at the
path it dialed, the ticket's string, and then granted what its token names.
A token that grants nothing at the ticket's string gives it no rights of its
own. Whether it reads the pulled broadcast is decided at the ticket's path.
So a token for `live/<id>/cam` lets it read that ticket and nothing else,
and a token for every path reads and publishes as it would at `/`.

The media relay serves only a ticket whose path is its peer's own, such as
`live/<peer>/<name>`. It refuses a session
that names any other ticket with `NotOwner`, whether it would pull the ticket
or read what was pushed there, since a viewer takes what it reads for the
ticket peer's broadcast. The media relay logs that reason. An iroh client
sees its session close as unauthorized, and an unidentified one as forbidden. A viewer's node refuses such a ticket too, before it
dials the media relay. A pull ends ten seconds after the last session that
named it.

| Pull limit | Default |
|---|---|
| Pulls the media relay holds at once | 256 |
| Pulls one client holds at once (an unidentified client by IP address, an identified one by endpoint id) | 16 |
| New dials one client may start in a burst | 8 |
| Time to earn one more dial | 5 s |

A pull dials the endpoint id the ticket names, at the addresses and home
relay that discovery (DNS, pkarr, mDNS) publishes for it. Whoever makes a
new endpoint id chooses those, so a client allowed to pull can make the
media relay send QUIC packets to any address, internal ones included, and
connect to any relay URL over HTTPS. What it sends there is a QUIC handshake
or an iroh relay request it does not choose, and it reads no answer. The
pull right and the limits above bound this. Grant pulls only to clients you
trust that far, or run the media relay where its network reaches nothing it
must not.

The per-client limits slow down one ordinary client, but they do not hold
off a determined one: a new endpoint id costs nothing to make, and many
unidentified clients behind one proxy share its address and so its limits. The limit
on the pulls the media relay holds at once is the bound that always holds.

## Native moq clients

A native moq client, such as OBS with a moq output or the `moq` CLI, is an
unidentified client like a browser, and dials the QUIC port directly:

- URL: `https://<host>:4443/<path>`, or `moqt://`. The path is the session's
  root, so `/` lets it name full paths.
- TLS: the certificate is self-signed, so the client either pins its
  SHA-256 fingerprint, which `http://<host>:4443/certificate.sha256` serves
  and moq-tokio fetches for an `http://` URL, or skips verification on a
  trusted network.
- Token: a JWT as `?jwt=<token>` in the URL, or as a SETUP token. An rcan
  chain is refused, since the client proves no key.
- Paths: it publishes under the token's publish prefixes, outside the peer
  areas `live/` and `rooms/`, which hold identified clients' spots, and
  on an open media relay under `anon/`. Viewers find the broadcast at that path.
- `--max-session`: the session closes as expired at the bound, with no
  GOAWAY, so the client dials again, with a fresh token if its token
  expired.

## Ports

| Port | Protocol | Carries |
|---|---|---|
| 4443 | UDP | QUIC with TLS: WebTransport over HTTP/3 for browsers, and moq over raw QUIC for native clients |
| 4443 | TCP | The web viewer, `/certificate.sha256` and moq-relay's HTTP routes, over plain HTTP |
| chosen by iroh | UDP | The media relay's iroh endpoint, for nodes |

The iroh endpoint also announces itself over mDNS, so a node on the same LAN
finds it by endpoint id without internet access.

## HTTP endpoints

| Path | Serves |
|---|---|
| `GET /` | The web viewer. `?name=<TICKET or name>` opens a broadcast |
| `GET /certificate.sha256` | The TLS certificate's fingerprint, which the page pins |
| `GET /announced`, `GET /announced/{prefix}` | The broadcast paths the session may read, one per line |
| `GET /fetch/{path}` | A group of a track |
| `GET /{path}` | Static files of the viewer, with CORS |

`/announced` and `/fetch` follow the same access checks as a WebTransport
session, and take a token as `?jwt=`. Over plain HTTP that token is visible
to the network.

The bundled viewer and publish page present no token, so on a private media
relay they reach only the public area.

## Environment variables

| Variable | Effect |
|---|---|
| `IROH_LIVE_RELAY_DATA` | The directory of the media relay's secret key file |
| `RUST_LOG` | The log filter. Without it, the media relay logs at `info` |

The media relay does not read `IROH_SECRET`. Its key lives in a file, see
[Files](#files). `RUST_LOG` takes the same filters as for `irl`, see
[`RUST_LOG`](cli.md#rust_log).

## Files

| File | Holds |
|---|---|
| `$IROH_LIVE_RELAY_DATA/iroh_secret_key`, or `<data dir>/iroh-live-relay/iroh_secret_key` | The media relay's secret key, which fixes its endpoint id |
| `--auth-key` | The JWT verification keys, read every second |

`<data dir>` is the platform's data directory, such as `~/.local/share` on
Linux. The media relay makes the directory and the key on its first start. A
file that does not hold a key is an error, never a reason to make a new one,
since every ticket through the media relay names its endpoint id. On Unix,
the file is readable by its user only.

## Examples

Run an open media relay for local development, which pulls any ticket:

```sh
cargo run -p iroh-live-relay -- --auth-open --auth-open-pulls --bind 127.0.0.1:4443
```

Run a private media relay for token holders, with its key in a persistent
directory:

```sh
export IROH_LIVE_RELAY_DATA=/var/lib/iroh-live-relay
iroh-live-relay --auth-key keys.jwk
```

Run a private media relay whose public area lets anyone watch `demo/`, for a
team whose members present rcan chains:

```sh
iroh-live-relay --rcan-principal <TEAM_KEY> --auth-public-subscribe demo
```
