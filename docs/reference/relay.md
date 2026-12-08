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
them, as moq-relay does without `--auth-url` or `--auth-public`.

On start, the media relay prints its endpoint id, its access mode with the
sessions it admits and pulls for, and the addresses it listens at:

```text
iroh endpoint: <ENDPOINT_ID>
access: open; every session reads everything, unidentified clients publish under anon/ and identified (iroh) clients at their own paths
  pulls: none; see --open-pulls
warning: access is open: anyone who reaches the relay reads every broadcast on it; ...
http port: 4443
iroh-live relay listening at http://localhost:4443
  WebTransport on UDP 4443; the page above connects to it for you
  needs a browser with WebTransport: Chromium, or Firefox 153+
```

The first SIGINT or SIGTERM drains the sessions of unidentified clients, and a second one ends
the media relay at once.

## Flags

| Flag | Default | Description |
|---|---|---|
| `--config <PATH>` | none | Reads these settings from a TOML file, below the flags on the command line, see [Config file](#config-file) |
| `--bind <ADDR>` | `[::]:4443` | WebTransport bind address, over UDP. With port 0, the media relay picks a port that is free over both UDP and TCP, so the web viewer can share it |
| `--http-bind <ADDR>` | the address `--bind` bound, over TCP, without `--tls-cert` or `--tls-acme` | HTTP bind address for the web viewer. The page connects to its own origin, so another port needs `?url=` |
| `--tls-cert <PATH>` | none | Serves WebTransport and HTTPS with this PEM certificate chain instead of a self-signed one. Needs `--tls-key` |
| `--tls-key <PATH>` | none | The PEM private key of `--tls-cert` |
| `--tls-acme <DOMAIN>` | none | Gets the certificate for this domain from Let's Encrypt over ACME, see [ACME](#acme). Repeatable, once per domain. Contradicts `--tls-cert` |
| `--tls-acme-contact <EMAIL>` | none | The email address of the ACME account |
| `--tls-acme-cache <DIR>` | `acme/` in the data directory | Keeps the ACME account key and certificate across restarts |
| `--tls-acme-staging` | off | Orders from Let's Encrypt's staging CA, whose certificates browsers do not trust, for trying out `--tls-acme` |
| `--tls-acme-directory <URL>` | Let's Encrypt | The directory URL of another ACME CA |
| `--tls-acme-ca <PATH>` | the public roots | Trusts only the CA certificates in this PEM file for the HTTPS of `--tls-acme-directory` |
| `--https-bind <ADDR>` | the address `--bind` bound, over TCP, with `--tls-cert` or `--tls-acme` | HTTPS bind address for the web viewer, which also answers the ACME challenge |
| `--auth-open` | off | Opens the media relay: anyone who reaches it reads every broadcast, see [Open](#open) |
| `--auth-key <PATH>` | none | Verifies JWTs from both kinds of client with the keys in this file, a JWK or a JWK set as `moq auth` writes them |
| `--rcan-principal <KEY[@ROOT]>` | none | Accepts rcan capability chains that this key issued, from iroh clients. `ROOT` limits what they grant. Repeatable, once per key |
| `--rcan-revoked <PATH>` | none | Refuses chains that hold a link this file lists, see [Revocation](#revocation) |
| `--auth-url <URL>` | none | Asks this auth server about every unidentified client's session, as moq-relay does |
| `--auth-public-publish <PREFIX>` | none | Lets sessions without a token publish under these prefixes |
| `--auth-public-subscribe <PREFIX>` | none | Lets sessions without a token subscribe under these prefixes |
| `--auth-own-paths <WHO>` | `none` | Lets these iroh clients also publish at their own paths: `none`, `tokens` or `everyone`, see [Private](#private) |
| `--max-session <DURATION>` | `24h` | Bounds how long a session admitted with a token lasts |
| `--max-token-lifetime <DURATION>` | `30d` | Refuses JWTs and chains that stay valid for longer, from when they are presented. `never` accepts any lifetime, and tokens that never expire |
| `--open-pulls` | off | Lets any session that may read a ticket's path make the media relay pull it, see [Pulls](#pulls) |
| `-h`, `--help` | | Prints the flags |

The prefix flags take a comma-separated list, such as `anon,demo`. A prefix
covers its path and every path beneath it, and the empty prefix `""` covers
every path. A wildcard such as `anon/**` is refused. `--auth-url` conflicts
with the `--auth-public-*` flags, as in moq-relay. Every `--auth-*` and
`--rcan-*` flag makes the media relay private, except `--auth-open`, the
duration flags and `--auth-own-paths none`.

Without `--tls-cert`, the TLS certificate is self-signed and generated at
startup, and the viewer is on plain HTTP, from where it pins the
certificate. With `--tls-cert` and `--tls-key`, WebTransport and the viewer
over HTTPS present that certificate, and plain HTTP is served only with
`--http-bind`. The viewer on that plain HTTP port cannot connect, since
browsers pin only certificates valid for two weeks at most, so send
browsers to the HTTPS one. The media relay reads both files again when they change, so
a renewed certificate needs no restart, as when a tool such as certbot
renews them. `--tls-acme` gets and renews the certificate itself instead.

### ACME

With `--tls-acme <DOMAIN>`, the media relay gets its certificate from Let's
Encrypt, or the CA of `--tls-acme-directory`, and serves it over
WebTransport and HTTPS as it would a `--tls-cert`. Repeat the flag for more
domains, which share one certificate. It renews the certificate before it
expires, with no restart, and keeps it with the account key in
`--tls-acme-cache`, by default `acme/` in the data directory, see
[Files](#files). Without that directory each start orders a new
certificate, and Let's Encrypt allows only a few of those per week for the
same domains.

The CA checks that the media relay holds each domain with the TLS-ALPN-01
challenge: it opens a TLS connection to TCP port 443 of the domain, which
the HTTPS listener answers. The challenge runs over TCP only, never over
QUIC, so the HTTPS listener has to be reachable on TCP port 443 of every
domain, either bound there, with `--bind [::]:443` or `--https-bind`, or
forwarded there. The media relay warns at startup when its HTTPS listener
is on another port. Until the first certificate arrives, handshakes other
than the CA's fail, and the log says `serving a new certificate` once it is
there. A wildcard domain needs a DNS-01 challenge, which the media relay
does not answer, so it refuses one, and an IP address too.

`--tls-acme-staging` orders from Let's Encrypt's staging CA, whose rate
limits are far higher and whose certificates browsers do not trust, to try
out a setup before production. Keep a separate `--tls-acme-cache` for it,
or clear the cache when switching to production, since the cached
certificate is served until it is due for renewal.

ACME needs the `acme` feature, which is on by default. It signs its
requests with ring or aws-lc-rs, so a build with `crypto-rind` alone leaves
it off and refuses `--tls-acme`.

### Config file

`--config <PATH>` takes every flag above from a TOML file. `--bind`,
`--http-bind`, `--tls-cert`, `--tls-key`, the `--tls-acme*` flags,
`--https-bind` and `--open-pulls` are top-level keys, named as the flags
with `_` for `-`, such as `tls_acme = ["relay.example.com"]`. The auth settings go in
an `[auth]` table, with these keys:

- `key`, `url` and `own_paths` for `--auth-key`, `--auth-url` and
  `--auth-own-paths`.
- `max_token_lifetime` and `max_session` under their flags' names.
- `public_publish` and `public_subscribe` for the `--auth-public-*` flags.
- `rcan_principals` and `rcan_revoked` for the `--rcan-*` flags.

A list flag is an array, such as `public_subscribe = ["demo"]`, a switch is a
boolean, and a value or a duration is a string, such as
`own_paths = "tokens"` or `max_session = "12h"`. An unknown key is an error.
A relative path in the file, such as `key = "public.jwk"`, resolves against
the media relay's working directory, as on the command line, and not
against the file's directory.
A flag on the command line replaces the file's value, a list included.
[Run a media relay](../guides/run-relay.md#from-a-config-file) has an
example.

### moq-relay settings

The media relay runs moq-relay inside it, and a `[moq]` table in the config
file takes moq-relay's own settings, with the keys of moq-relay's config
file. The ones that matter most:

- `[moq.cache]`: how much memory the group cache may use.
- `[moq.limits.client]`: the per-session limits, which iroh clients get too.
- `drain_timeout`: how long a session may keep running after a shutdown
  signal, 10 seconds by default.
- `[moq.internal] listen`: an ops listener with Prometheus `/metrics`,
  `/health`, `/nodes` and `/sessions`. It asks for no credential, lists
  every session with its address and path, and takes
  `POST /sessions/revalidate`, which has the media relay decide its
  sessions again. Bind it to loopback: the media relay warns when it
  listens anywhere else, a private network included, which then needs a
  firewall in front.
- `[moq.stats]`: live stats published as MoQ broadcasts under
  `moq.stats.prefix`, `.stats` by default. They name every session's path,
  and any session that may read the prefix reads them, so the media relay
  warns when a public subscribe prefix covers it, or the relay is open.
- `[moq.quic]`, `[moq.runtime]`: QUIC tuning and worker threads.
- `[moq.cluster]` and `[moq.connect]`: the peers the media relay dials to
  form a cluster, and how it dials them.

```toml
[moq]
drain_timeout = "20s"

[moq.internal]
listen = "127.0.0.1:9100"

[moq.cluster]
connect = ["https://relay-eu.example.com"]
```

The media relay sets the listeners, TLS and auth itself, so the table
refuses `listen.bind`, `listen.tcp`, `listen.unix`, `listen.tls.cert`,
`listen.tls.key`, `listen.tls.generate`, `web.http.listen`,
`web.https.listen`, `web.https.cert`, `web.https.key`, `web.ws`, `auth`,
`file`, `log` and `handoff`, and names the flag to use instead. It refuses
moq-relay's released `server`, `client` and `listen.listen` keys too. It
refuses `cluster.lan`: moq-relay lets a LAN peer read and publish every
path, past the media relay's access settings. It refuses
`connect.tls.insecure`, which would let anyone on the network path pose as
a cluster peer. Pin a peer's certificate with `connect.tls.fingerprint`
instead, or trust its CA with `connect.tls.root`; the media relay warns
that a pinned certificate must be pinned again when it is renewed. These
refusals apply to the config file: an application that embeds the media
relay and builds its `Config` in code gets its `moq` settings as they
are. The client CAs of `listen.tls.root`,
`web.https.root` and `cluster.listen.root` need `--auth-url`, since only an
auth server weighs the certificates they verify, and the media relay
refuses them without it. moq-relay's
[config reference](https://doc.moq.dev/bin/relay/config) documents the rest.

A clustered media relay shares its broadcasts with the peers it dials, as
moq-relay does: each peer reads every broadcast on it and publishes at any
path, whatever the access settings say, and the media relay warns about
this, open or private. List only relays you trust as much as this one.
A peer that dials this media relay is admitted like any
session, by its token or the public area. It becomes a cluster peer, whose
broadcasts count as routes rather than ingest, only with a grant that names
a link, which only an `--auth-url` server such as `moq auth serve
--mtls-link peer` gives today.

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

*Own paths* are the paths that name a client's endpoint id:
`live/<id>/...` and `rooms/<id>/...`. Only iroh clients have an endpoint id.
A viewer takes a broadcast under `live/` or `rooms/` for the publisher its
path names, so in either access mode, whatever a token grants, an iroh client
publishes there only at its own paths, and an unidentified client not at
all. A grant is
a set of prefixes, which cannot say "everything except `live/`", so a
publish grant of `""` or `live` is narrowed to the client's own paths: a
token that should also publish elsewhere names those prefixes, such as
`studio`.

### Open

With `--auth-open` the media relay is open, and verifies no tokens:

- An iroh client reads the whole media relay and publishes at its own paths.
- An unidentified client reads the whole media relay and publishes under `anon/`, which
  keeps it out of `live/` and `rooms/`.

Anyone who reaches an open media relay reads every broadcast on it, so it
suits local and development use. The media relay warns at every start that
it is open.

### Private

With any other `--auth-*` or `--rcan-*` setting the media relay is private:

- A session with a valid token gets what the token grants, and nothing more,
  except that it publishes under `live/` and `rooms/` only at its
  [own paths](#access). A token that does not verify is refused, and so is one the media relay
  has no key or principal for, a SETUP token of another kind, and one that
  is not UTF-8. A new session that presents a credential never falls back
  to the public area, so a client that expects its token to be checked never
  ends up anonymous.
- A session without any credential gets exactly the `--auth-public-*`
  prefixes, rooted at `/`, for both kinds of client alike. Without
  prefixes it is refused.
- `--auth-own-paths tokens` adds an iroh client's own paths when it holds
  a chain from a principal without a root, which is bound to the client's
  key, or a JWT that already lets it publish somewhere and may grant every
  path: rooted at `/` and signed by a key without a scope. A JWT is a bearer
  token, so a read-only one never adds them: a viewer link shared with
  `?jwt=` would otherwise let anyone who opens it publish.
- `--auth-own-paths everyone` adds them for every iroh client, with any
  token or without one, so a token never grants less than no token. Anyone
  can make a new endpoint id, so then anyone may publish.
- A session admitted with a token lasts at most `--max-session`. At that
  bound the media relay sends an iroh client a GOAWAY, and the client dials
  a new session with its token while the old one serves for up to five
  seconds. The client sees no refusal. An unidentified client gets no GOAWAY: moq-relay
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
- `--auth-url` with an `--auth-public-*` prefix, on the command line or in a
  config file.
- A public publish prefix that reaches `live/<id>/...` or `rooms/<id>/...`,
  such as `live`, `rooms/<id>` or `""`. Viewers could not tell an anonymous
  publisher there from the real one. Use `--auth-public-subscribe` for
  read-only access.
- An empty prefix next to others in a public prefix list, such as the
  trailing comma of `--auth-public-subscribe demo,`. The empty prefix covers
  every path, so pass it alone, as `''`, if that is meant.
- A private media relay that would admit no reader: no key, no principal, no
  public subscribe prefix and no `--auth-url`.
- `--auth-own-paths tokens` without `--auth-key` or `--rcan-principal`, and
  `--rcan-revoked` without `--rcan-principal`.
- An `--rcan-principal` root with `*` or `**`, one that is not a valid path,
  and an empty one after the `@`, as an unset variable in `$KEY@$ROOT`
  leaves.
- A key passed to `--rcan-principal` twice, with one root or two.
- An `--rcan-revoked` file that cannot be read, or that has a line that is
  no link.
- A `--max-session` under a second, or a zero `--max-token-lifetime`.
- An `--rcan-principal` that is the media relay's own endpoint id. Its
  secret key sits in the relay's data directory, so anyone who reads that
  directory, from a backup or a shared volume, could mint any chain.

### Which verifier decides a token

An unidentified client's JWT is verified with the keys of `--auth-key`, the same keys an
iroh client's JWT is, or goes to the server of `--auth-url`, which decides
unidentified clients only. With `--auth-url` the server alone decides an unidentified client: the
media relay's own rules, `--max-token-lifetime`, `--max-session`, the refusal
of a chain, and the limit on
publishing under `live/` and `rooms/`, then hold for iroh clients only, so
the server must keep unidentified clients out of those paths itself, and the
media relay warns about it at every start. An unidentified client cannot
present an rcan chain, since it has no key to bind one to. An iroh client's
JWT goes to the keys of `--auth-key`, and its chain (`rcan2:...`) to the
`--rcan-principal` keys. The media relay decides an iroh session on the first
of the client's `RelayConfig::tokens`, and a chain needs an `iroh://` relay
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
- A session whose token still verifies but now grants something else, more
  or less, gets a GOAWAY. The client's new session gets the new grant, and
  the old one serves until then, for at most five seconds.
- A session whose grant stays the same keeps serving until the new
  decision's expiry, or `--max-session` if that comes first. An embedded
  policy that sets an earlier expiry thus ends the session then. A session
  that names a ticket ends with the earlier of its two decisions.
- A session keeps serving while its policy decides it again. A policy that
  does not answer within ten seconds leaves the session as it was, and the
  next change asks again.
- An unidentified client's session is decided again by the same rules. One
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
media relay ignores them. A principal's `ROOT` then limits the grant to the
paths at or below it. A chain that grants no path is refused, and a chain
stays valid until its earliest link expires. Every link must name the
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

### Revocation

The media relay refuses a chain that holds a link its `--rcan-revoked` file
lists, and so every chain delegated on from that link. The file holds one
link per line, as the lowercase base32 of its encoding, which `irl rcan
revoke` prints. Blank lines and lines starting with `#` are skipped. Every
other line must be a whole link whose signature verifies, so a typo, a
pasted `rcan2:` token or a comment after a link is an error: the media relay
refuses to start with such a line, and keeps the links last read when a
changed file has one.

The media relay reads the file again every second, and decides every live
iroh session again when the list changed, so a session through a newly
revoked link closes. A new link applies at once. A list that drops a link
applies only when the next check reads the same file, and a file that is
gone or cannot be read keeps the links last read, so a file caught
mid-rewrite lifts no revocation. Write the new list to another file, such
as `revoked.txt.new`, and rename it over the old one with
`mv revoked.txt.new revoked.txt`, so the media relay never reads it
half-written: its new links still apply at once, and the links it drops on
the second check. A byte order mark at the start of the file and Windows
line endings are fine.

A line revokes one link, not a key. A link names the key it delegates to,
and the holder of the link before it can sign a new link to that same key,
which no line in the file covers. When a device's key leaks, revoke its
link, and have whoever delegated to it stop doing so, or revoke their link
too and issue the rest of the chain again.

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
- with `--open-pulls`, a session the media relay admits to read the ticket's
  path. On an open media relay that is every session. On a private one it is
  a token holder, or a session without a token whose public prefixes reach
  the path.

JWT claims cannot tell reading from pulling, so a JWT never pulls without
`--open-pulls`. On a private media relay, `--auth-key` with `--open-pulls`
lets a JWT that reads the ticket's path pull it.

A media relay that verifies no tokens and lacks `--open-pulls` pulls nothing.
With `--auth-url`, unidentified clients pull nothing, and the media relay
neither mounts a ticket for them nor checks who owns its path: the server
decides the path they dialed as it is. A session that names a ticket but
may not pull it still reads the ticket's path, if it may read there. It then
gets what the publisher pushed, and waits for a publisher that has not pushed
yet.

An iroh client that names a ticket gets two decisions. Its own rights, what
it may publish, are decided at the path it dialed, the ticket's string.
Whether it reads the pulled broadcast is decided at the ticket's path. So a
token for `live/<id>/cam` lets it read that ticket and nothing else.

The media relay serves only a ticket whose path is its peer's own, such as
`live/<peer>/<name>` or `rooms/<peer>/<topic>/<name>`. It refuses a session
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
- Paths: it publishes under the token's publish prefixes, outside `live/`
  and `rooms/`, which hold identified clients' own paths, and on an open
  media relay under `anon/`. Viewers find the broadcast at that path.
- `--max-session`: the session closes as expired at the bound, with no
  GOAWAY, so the client dials again, with a fresh token if its token
  expired.

## Ports

| Port | Protocol | Carries |
|---|---|---|
| 4443 | UDP | QUIC with TLS: WebTransport over HTTP/3 for browsers, and moq over raw QUIC for native clients |
| 4443 | TCP | The web viewer, `/certificate.sha256` and moq-relay's HTTP routes, over plain HTTP, or over HTTPS with `--tls-cert` or `--tls-acme`. Over HTTPS it also takes MoQ sessions from clients that dial `tls://`, admitted like any other |
| 443 | TCP | With `--tls-acme`, the CA's TLS-ALPN-01 challenge, which has to reach the HTTPS listener here, bound or forwarded |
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

`/announced` and `/fetch` follow the same access rules as a WebTransport
session, and take a token as `?jwt=`. Over plain HTTP that token is visible
to the network.

The bundled viewer and publish page present no token, so on a private media
relay they reach only the public area.

## Environment variables

| Variable | Effect |
|---|---|
| `IROH_LIVE_RELAY_DATA` | The directory of the media relay's secret key file, and of the ACME cache |
| `RUST_LOG` | The log filter. Without it, the media relay logs at `info` |

The media relay does not read `IROH_SECRET`. Its key lives in a file, see
[Files](#files). `RUST_LOG` takes the same filters as for `irl`, see
[`RUST_LOG`](cli.md#rust_log).

## Files

| File | Holds |
|---|---|
| `$IROH_LIVE_RELAY_DATA/iroh_secret_key`, or `<data dir>/iroh-live-relay/iroh_secret_key` | The media relay's secret key, which fixes its endpoint id |
| `--auth-key` | The JWT verification keys, read every second |
| `--rcan-revoked` | Revoked chain links, read every second |
| `--tls-acme-cache`, or `$IROH_LIVE_RELAY_DATA/acme`, or `<data dir>/iroh-live-relay/acme` | The ACME account key and the certificate with its key |

`<data dir>` is the platform's data directory, such as `~/.local/share` on
Linux. The media relay makes the directory and the key on its first start. A
file that does not hold a key is an error, never a reason to make a new one,
since every ticket through the media relay names its endpoint id. On Unix,
the file is readable by its user only.

## Examples

Run an open media relay for local development, which pulls any ticket:

```sh
cargo run -p iroh-live-relay -- --auth-open --open-pulls --bind 127.0.0.1:4443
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
iroh-live-relay --rcan-principal <TEAM_KEY> --auth-own-paths tokens --auth-public-subscribe demo
```

Read every setting from a file, with a shorter session bound:

```sh
iroh-live-relay --config relay.toml --max-session 1h
```
