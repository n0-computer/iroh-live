# `iroh-live-relay` reference

`iroh-live-relay` is the media relay server. It serves broadcasts to browsers
over WebTransport and to iroh clients over iroh.
[iroh relays and media relays](../concepts/relays.md) explains what a media
relay does, and [Run a media relay](../guides/run-relay.md) how to deploy one.

```text
cargo run -p iroh-live-relay -- [FLAGS]
```

On start, the media relay prints its endpoint id, its access mode with one
line per kind of session, and the addresses it listens at:

```text
iroh endpoint: <ENDPOINT_ID>
access: open (no --auth-* or --rcan-* flag)
  browsers: subscribe everything, publish under anon/
  iroh clients: subscribe everything, publish at their own paths
warning: access is open: anyone who reaches the relay ...
http port: 4443
iroh-live relay listening at http://localhost:4443
  WebTransport on UDP 4443; the page above connects to it for you
  needs a browser with WebTransport: Chromium, or Firefox 153+
```

The first SIGINT or SIGTERM drains the browser sessions, and a second one ends
the media relay at once.

## Flags

| Flag | Default | Description |
|---|---|---|
| `--config <PATH>` | none | Reads these settings from a TOML file, below the flags on the command line, see [Config file](#config-file) |
| `--bind <ADDR>` | `[::]:4443` | WebTransport bind address, over UDP. With port 0, the media relay picks a port that is free over both UDP and TCP, so the web viewer can share it |
| `--http-bind <ADDR>` | the address `--bind` bound, over TCP | HTTP bind address for the web viewer. The page connects to its own origin, so another port needs `?url=` |
| `--auth-key <PATH>` | none | Verifies JWTs from browsers and iroh clients with the keys in this file, a JWK or a JWK set as `moq auth` writes them |
| `--rcan-principal <KEY[@ROOT]>` | none | Accepts rcan capability chains that this key issued, from iroh clients. `ROOT` limits what they grant. Repeatable |
| `--rcan-mount <NAME>` | `moq` | The first segment of chain resources: the moq path `P` is the resource `<NAME>/P/` |
| `--rcan-revoked <PATH>` | none | Refuses chains that hold a link this file lists, see [Revocation](#revocation) |
| `--auth-url <URL>` | none | Asks this auth server about every browser session, as moq-relay does |
| `--auth-public <PREFIX>` | none | Lets sessions without a token publish and subscribe under these prefixes |
| `--auth-public-publish <PREFIX>` | none | Lets sessions without a token publish under these prefixes |
| `--auth-public-subscribe <PREFIX>` | none | Lets sessions without a token subscribe under these prefixes |
| `--auth-public-own-paths` | off | Lets iroh clients without a token publish at their own paths |
| `--auth-own-paths` | off | Lets iroh clients with a verified token also publish at their own paths |
| `--max-session <DURATION>` | `24h` | Bounds how long a session admitted with a token lasts |
| `--max-token-lifetime <DURATION>` | `30d` | Refuses JWTs and chains that stay valid for longer, from when they are presented |
| `--allow-unexpiring-tokens` | off | Accepts tokens that never expire, and chains with a link that never does |
| `--auth-key-pulls` | off | Lets a JWT that reads a ticket's path make the media relay pull it. Needs `--auth-key` |
| `--open-pulls` | off | Lets any session that may read a ticket's path make the media relay pull it, see [Pulls](#pulls) |
| `-h`, `--help` | | Prints the flags |

The prefix flags take a comma-separated list, such as `anon,demo`. A prefix
covers its path and every path beneath it, and the empty prefix `""` covers
every path. A wildcard such as `anon/**` is refused. `--auth-url` conflicts
with the `--auth-public` flags, as in moq-relay. Every `--auth-*` and
`--rcan-*` flag makes the media relay private.

TLS certificates are self-signed and generated at startup. There is no ACME.

### Config file

`--config <PATH>` takes every flag above from a TOML file. `--bind`,
`--http-bind` and `--open-pulls` are top-level keys. The auth settings go in
an `[auth]` table, with these keys:

- `key`, `key_pulls`, `url` and `own_paths` for `--auth-key`,
  `--auth-key-pulls`, `--auth-url` and `--auth-own-paths`.
- `max_token_lifetime`, `max_session` and `allow_unexpiring_tokens` under
  their flags' names.
- An `[auth.public]` table with `publish_and_subscribe`, `publish`,
  `subscribe` and `own_paths` for the `--auth-public*` flags.
- An `[auth.rcan]` table with `principals`, `mount` and `revoked` for the
  `--rcan-*` flags.

A list flag is an array, such as `subscribe = ["demo"]`, a switch is a
boolean, and a duration is a string, such as `max_session = "12h"`. An
unknown key is an error. A flag on the command line replaces the file's
value, a list included. [Run a media relay](../guides/run-relay.md#from-a-config-file)
has an example.

## Access

*Own paths* are the paths that name a client's endpoint id:
`live/<id>/...` and `rooms/<id>/...`. Only iroh clients have an endpoint id.

### Open

Without any `--auth-*` or `--rcan-*` flag the media relay is open, and
verifies no tokens:

- An iroh client reads the whole media relay and publishes at its own paths.
- A browser reads the whole media relay and publishes under `anon/`, which
  keeps it out of `live/` and `rooms/`.

The media relay warns at every start that it is open.

### Private

With any `--auth-*` or `--rcan-*` flag the media relay is private:

- A session with a valid token gets what the token grants, and nothing more.
  `--auth-own-paths` adds an iroh client's own paths. A token that does not
  verify is refused. It never falls back to the public area.
- A session without a token gets exactly the `--auth-public*` prefixes,
  rooted at `/`, for browsers and iroh clients alike. Without prefixes it is
  refused. `--auth-public-own-paths` adds an iroh client's own paths.
- A session admitted with a token lasts at most `--max-session`. At that
  bound the media relay sends a GOAWAY, and an iroh client dials a new
  session with its token while the old one serves for up to five seconds.
  The client sees no refusal. A session whose token expires first closes as
  expired.
- A token without an expiry, or a chain with a link that never expires, is
  refused, unless `--allow-unexpiring-tokens` is set. A token valid for
  longer than `--max-token-lifetime` is refused either way.

A private media relay with public prefixes has a *public area*. For example,
`--auth-key public.jwk --auth-public-subscribe demo` lets anyone watch
`demo/`, and only token holders read the rest.

The media relay refuses to start when the flags contradict each other:

- A public publish prefix that reaches `live/<id>/...` or `rooms/<id>/...`,
  such as `live`, `rooms/<id>` or `""`. Viewers could not tell an anonymous
  publisher there from the real one. Use `--auth-public-subscribe` for
  read-only access.
- A private media relay that would admit no reader: no key, no principal, no
  public subscribe prefix and no `--auth-url`.
- `--auth-own-paths` or `--allow-unexpiring-tokens` without `--auth-key` or
  `--rcan-principal`, `--rcan-mount` or `--rcan-revoked` without
  `--rcan-principal`, and `--auth-key-pulls` without `--auth-key`.
- An `--rcan-principal` root with `*` or `**`, or one that is not a valid
  path, an `--rcan-mount` that is no valid path, and an `--rcan-revoked` file
  that cannot be read.
- A zero `--max-session` or `--max-token-lifetime`.

### Which verifier decides a token

| Token | Browsers | iroh clients |
|---|---|---|
| A JWT | moq-auth's reference policy with `--auth-key`, or the server of `--auth-url` | The keys of `--auth-key` |
| An rcan chain (`rcan2:...`) | Refused: a browser has no key to bind a chain to | The `--rcan-principal` whose key issued the first link |

JWTs suit browsers, and chains suit iroh clients. A chain is bound to the
client's endpoint id, while a JWT works for whoever holds it. The media relay
decides an iroh session on one token, the first of the client's
`RelayConfig::tokens`. A chain needs an `iroh://` relay link, and the key its
last link names. A client may also sign one more link to the media relay's
endpoint id, which only that media relay accepts.

`--auth-url` decides browsers only, so iroh clients then need `--auth-key` or
`--rcan-principal`, and the media relay warns without them. An iroh client's
JWT that caps a rate, `{"path": [...], "rate": bps}`, is refused: the media
relay does not enforce rate caps on iroh sessions, and dropping the cap would
grant more than the token states.

A browser presents its JWT as `#jwt=<token>` in the viewer's URL, as
`?jwt=<token>`, or as a SETUP token. A session that presents two different
JWTs is refused.

### Key changes

The media relay reads the key file again when it changes, and checks it once
a second. A new session sees the change at once, and every live iroh session
is decided again:

- A session whose token no longer verifies closes as unauthorized.
- A session whose token still verifies but now grants something else, more
  or less, gets a GOAWAY. The client's new session gets the new grant, and
  the old one serves until then, for at most five seconds.
- A browser session keeps its grant until its token or `--max-session`
  expires.

A file that is gone refuses every token and closes the iroh sessions it
admitted. A file that is there but does not parse, as it may be for a moment
while an editor rewrites it, refuses new tokens and leaves live sessions
alone until it parses again. To revoke every token, remove the file or write
a set without its keys.

Principals are fixed for the media relay's lifetime. Removing one takes a
restart.

### Chains

A chain grants what all its links grant together. The media relay reads each
link's capability in the resource form, where the moq path `P` is the
resource `<mount>/P/`:

| Verbs on `<mount>/P/` | The client may |
|---|---|
| `read` | subscribe under `P` |
| `write` | publish under `P` |
| `read` and `use` | have the media relay pull a ticket under `P`, see [Pulls](#pulls) |

A resource without the trailing `/`, a resource under another mount, and a
range that is no whole subtree grant nothing here. A principal's `ROOT` then
limits the grant to the paths at or below it. A chain that grants no path is
refused. [Use tokens](../advanced/tokens.md#delegate-with-rcan) shows how to
issue chains, and
[Capability chains](../internals/auth-explained.md#capability-chains) has
the format.

The media relay checks a chain's link count, the size of each link, its
format version, and that its links follow each other from a principal it
trusts, before it verifies any signature.

### Revocation

A chain stays valid until its earliest link expires, unless the media relay
lists one of its links in its `--rcan-revoked` file. The file holds one link
per line, as the lowercase base32 of its encoding, which `irl rcan revoke`
prints. Blank lines and lines starting with `#` are skipped. The media relay
reads the file again every second, and decides every live iroh session again
when the list changed, so a session through a newly revoked link closes. A
file that cannot be read later keeps the links last read.

### Startup line

The startup line of a private media relay lists what each kind of session
gets:

```text
access: private (from --auth-key, --auth-public-subscribe, --rcan-principal)
  without a token: browsers and iroh clients subscribe demo, publish nothing
  JWTs: verified with public.jwk, for browsers and iroh clients
  rcan chains: 1 principal (b5f4a1c2e0 at /), resources under moq/, iroh clients only
  with a token: the token's grant, for at most 24h; tokens valid for at most 30d
```

## Embedding

An application that embeds the media relay owns its iroh endpoint and
router:

- `Relay::bind(config, endpoint)` checks the config, reads its files and
  binds the browser listeners. The media relay's endpoint id is the
  endpoint's.
- `relay.mount(router)` adds the iroh session handler under the moq ALPNs,
  next to the application's own protocols.
- `relay.run()` serves until a drain ends.

`bind_endpoint()` binds the endpoint the CLI uses, with the key from the data
directory, and `run(config)` is the CLI's whole composition. This media relay
admits only the iroh clients in a contact list:

```rust,ignore
use iroh::protocol::Router;
use iroh_live_relay::{Config, Relay};

let endpoint = iroh_live_relay::bind_endpoint().await?;
let relay = Relay::bind(config, endpoint.clone()).await?;
let access = relay.access().clone();
access.set_iroh_policy(
    access
        .default_iroh_policy()
        .filter(move |request| contacts.read().expect("poisoned").contains(request.peer())),
)?;
let router = relay
    .mount(Router::builder(endpoint))
    .accept(b"example/echo/0".to_vec(), Echo)
    .spawn();
relay.run().await?;
router.shutdown().await.ok();
```

`Relay::access` returns the media relay's `Access`, which holds its key file,
revocations and token verifier. A clone stays usable after `run` takes the
relay:

- `set_iroh_policy` replaces the policy for iroh clients and decides the
  live sessions again. Compose the new policy from `default_iroh_policy()`,
  `tokens()` or `anonymous_policy()` to keep the media relay's checks. The
  media relay's tokens still decide pulls.
- `reauthorize_all` decides the live sessions again, after the state a
  filter reads changed.
- A custom policy on a media relay without auth settings needs
  `Config::access` set to `AccessMode::Private`, since browsers would read
  every broadcast there.

`web_routes()` and `with_web` add HTTP routes, and `with_signals(false)` with
`shutdown_trigger()` hands the drain to the application.
`Config::default()` holds the command line's defaults, and `Config::auth`
holds the auth settings, as in the config file: `config.auth.rcan.principals`
for `--rcan-principal`, or `config.auth.public.subscribe` for
`--auth-public-subscribe`. `Config::access` and `Config::pull_limits` have no
flags.

## Pulls

A session that names a broadcast ticket as its path asks the media relay to
*pull* it. The media relay then dials the ticket's publisher over iroh, and
serves the broadcast under that name. That makes the media relay dial an
endpoint the client chose and spend its pull limits, so pulling is a right
of its own. The media relay pulls only for:

- a session with a chain that grants `read` and `use` on the ticket's path,
- with `--auth-key-pulls`, a session with a JWT that grants reading the
  ticket's path. JWT claims cannot tell reading from pulling, so without the
  flag no JWT pulls, or
- with `--open-pulls`, a session the media relay admits to read the ticket's
  path. On an open media relay that is every session. On a private one it is
  a token holder, or a session without a token whose public prefixes reach
  the path.

A media relay that verifies no tokens and lacks `--open-pulls` pulls nothing.
With `--auth-url`, browsers pull nothing. A session that names a ticket but
may not pull it still reads the ticket's path, if it may read there. It then
gets what the publisher pushed, and waits for a publisher that has not pushed
yet. The media relay refuses a session that names a ticket with a token, since
the token belongs in the session's credentials and a path shows up in logs.

An iroh client that names a ticket gets two decisions. Its own rights, what
it may publish, are decided at the path it dialed, the ticket's string.
Whether it reads the pulled broadcast is decided at the ticket's path. So a
token for `live/<id>/cam` lets it read that ticket and nothing else.

The media relay pulls only a ticket whose path is the publisher's own, such as
`live/<peer>/<name>` or `rooms/<peer>/<topic>/<name>`, and refuses others with
`NotOwner`. A pull ends ten seconds after the last session that named it.

| Pull limit | Default |
|---|---|
| Pulls the media relay holds at once | 256 |
| Pulls one client holds at once (a browser by IP address, an iroh client by endpoint id) | 16 |
| New dials one client may start in a burst | 8 |
| Time to earn one more dial | 5 s |

An application that embeds the media relay sets other limits in
`Config::pull_limits`.

## Ports

| Port | Protocol | Carries |
|---|---|---|
| 4443 | UDP | WebTransport over HTTP/3, for browsers |
| 4443 | TCP | The web viewer, `/certificate.sha256` and moq-relay's HTTP routes, over plain HTTP |
| chosen by iroh | UDP | The media relay's iroh endpoint, for nodes |

The iroh endpoint also announces itself over mDNS, so a node on the same LAN
finds it by endpoint id without internet access.

## HTTP endpoints

| Path | Serves |
|---|---|
| `GET /` | The web viewer. `?name=<TICKET or name>` opens a broadcast, and `#jwt=<TOKEN>` presents a token |
| `GET /certificate.sha256` | The TLS certificate's fingerprint, which the page pins |
| `GET /announced`, `GET /announced/{prefix}` | The broadcast paths the session may read, one per line |
| `GET /fetch/{path}` | A group of a track |
| `GET /{path}` | Static files of the viewer, with CORS |

`/announced` and `/fetch` follow the same access rules as a WebTransport
session, and take a token as `?jwt=`. Over plain HTTP that token is visible
to the network.

The viewer reads its token from the URL fragment, `#jwt=`, which the browser
never sends to a server, and removes it from the address bar. It still reads
`?jwt=` from older links, but the query reaches the server and its logs. It
sends the token only to a media relay on its own origin.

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
| `--auth-key` | The JWT verification keys, read again when the file changes |
| `--rcan-revoked` | Revoked chain links, read every second |

`<data dir>` is the platform's data directory, such as `~/.local/share` on
Linux. The media relay makes the directory and the key on its first start. A
file that does not hold a key is an error, never a reason to make a new one,
since every ticket through the media relay names its endpoint id. On Unix,
the file is readable by its user only.

## Examples

Run a media relay for local development, which pulls any ticket:

```sh
cargo run -p iroh-live-relay -- --open-pulls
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
iroh-live-relay --rcan-principal <TEAM_KEY> --auth-own-paths --auth-public-subscribe demo
```

Read every setting from a file, with a shorter session bound:

```sh
iroh-live-relay --config relay.toml --max-session 1h
```
