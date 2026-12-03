# Run a media relay

This page runs `iroh-live-relay` for others to use. For a first try on one
machine, the [Watch in a browser](browsers.md) guide
is enough. The [`iroh-live-relay` reference](../reference/relay.md) lists every flag.

## In short

```sh
cargo build --release -p iroh-live-relay
./target/release/iroh-live-relay --auth-key public.jwk   # private: token holders only
```

## Start it

```sh
cargo build --release -p iroh-live-relay
./target/release/iroh-live-relay
```

It prints its endpoint id, which publishers pass to `irl publish --relay`,
its access mode, and the address of its web viewer. It logs at `info` unless
`RUST_LOG` says otherwise.

Open these ports:

- UDP 4443 for WebTransport, the browsers' connection.
- TCP 4443 for the web viewer, over plain HTTP.
- Outgoing UDP for the media relay's iroh endpoint. It needs no fixed incoming
  port, since iroh punches through NAT and falls back to an iroh relay.

Keep the secret key. It lives in `$IROH_LIVE_RELAY_DATA/iroh_secret_key`, or
under the platform's data directory, and it fixes the media relay's endpoint id.
Back it up, and set `IROH_LIVE_RELAY_DATA` to a persistent volume in a
container. A new key means a new endpoint id, which every publisher has to
learn again.

## Choose an access mode

Without auth flags the media relay is *open*. It suits a media relay on your
own machine or a trusted network:

- **Anyone who reaches the media relay reads every broadcast on it**, over
  WebTransport or by its endpoint id. The media relay warns about this at
  every start.
- An iroh client may publish only at its own paths, the paths that name its
  endpoint id. A browser may publish only under `anon/`.
- The media relay pulls no tickets, so a browser opens a ticket only once its
  publisher pushed it, or after you pass `--open-pulls`.
- TLS uses a self-signed certificate, made at every start. The web page pins
  its fingerprint, which works only when the page itself is loaded over plain
  `http://`. There is no ACME.

Any `--auth-*` or `--rcan-*` flag makes the media relay *private*. A session
with a valid token gets what the token grants. A session without one gets
the `--auth-public*` prefixes, or is refused. The startup line says which
mode the media relay runs in and why.

Make a key pair and sign JWTs with the `moq` CLI from moq-cli, and give the
media relay only the public key:

```sh
cargo install moq-cli
moq auth generate --algorithm ES256 --out private.jwk --public public.jwk

# A viewer: read everything for 8 hours.
moq auth sign --key private.jwk --subscribe '' --ttl 8h > viewer.jwt
# A publisher with a known endpoint id: its own paths, read everything.
moq auth sign --key private.jwk \
  --publish "live/$PUBLISHER_ID" --publish "rooms/$PUBLISHER_ID" \
  --subscribe '' --ttl 12h > publisher.jwt
```

Then pick the flags for the media relay you want:

```sh
# Private: only token holders.
iroh-live-relay --auth-key public.jwk

# Private, and any token holder also publishes at its own paths, so one
# shared token with --subscribe '' serves every member.
iroh-live-relay --auth-key public.jwk --auth-own-paths

# A public area: anyone watches demo/, and only token holders read the rest
# and publish.
iroh-live-relay --auth-key public.jwk --auth-public-subscribe demo

# Anyone may push at their own iroh paths, and only members watch.
iroh-live-relay --auth-key public.jwk --auth-public-own-paths

# iroh members only, with rcan chains that the team key issues.
iroh-live-relay --rcan-principal <TEAM_KEY> --auth-own-paths

# Members with a JWT may also have the media relay pull tickets they read.
iroh-live-relay --auth-key public.jwk --auth-key-pulls
```

A token grants exactly what it states. A subscribe-only token publishes
nothing unless the media relay runs `--auth-own-paths`, which applies to JWTs
and to principals at the media relay's root, not to a principal limited to a
root below it. Give browsers JWTs and iroh clients rcan chains: a chain is
bound to the client's key, and a JWT is not.
[Use tokens](../advanced/tokens.md#on-the-media-relay) shows how clients
present a token, and how to issue rcan chains with `irl rcan`.

### From a config file

`--config <PATH>` reads the same settings from a TOML file. The auth
settings go in an `[auth]` table, and an unknown key is an error. A flag on
the command line replaces the file's value, so `iroh-live-relay --config
relay.toml --max-session 1h` keeps everything else from the file. This file
runs a private media relay for a team. Browsers present JWTs, and members'
iroh clients present rcan chains from the team key. Both may have the media
relay pull tickets, and anyone may watch `demo/`:

```toml
[auth]
# The public key that `moq auth generate` wrote, for JWTs.
key = "/etc/iroh-live-relay/public.jwk"
# A JWT may make the relay pull tickets wherever it reads.
key_pulls = true
# Token holders also publish at their own paths.
own_paths = true
max_token_lifetime = "7d"
max_session = "12h"

[auth.rcan]
# The team key that `irl key team` prints. A chain from it may grant
# anything on the relay, and pulls where it grants read and use.
principals = ["TEAM_KEY"]
# Links that `irl rcan revoke` printed, one per line.
revoked = "/etc/iroh-live-relay/revoked"

[auth.public]
# Without a token, a session may only watch demo/.
subscribe = ["demo"]
```

The [relay reference](../reference/relay.md#config-file) lists the keys.

### Keys, expiry and revocation

- Tokens must expire, and so must every link of a chain. A private media
  relay refuses a token without an expiry unless you pass
  `--allow-unexpiring-tokens`, and one valid for longer than
  `--max-token-lifetime`, 30 days by default.
- A session admitted with a token lasts at most `--max-session`, 24 hours by
  default. The media relay then asks the client to reconnect, and an iroh
  client dials a new session with its token. `irl publish` keeps running.
- The media relay reads the key file again when it changes, and checks it
  once a second. Removing a key refuses it for new sessions at once, and
  closes the live iroh sessions it admitted within about a second. A browser
  session keeps its grant until its token or `--max-session` expires.
- An rcan chain stays valid until it expires, unless you list one of its
  links in the `--rcan-revoked` file: `irl rcan revoke <CHAIN> --link <N>`
  prints the line. The media relay reads the file every second and closes
  the live sessions of the chains it now refuses. Keep device links short,
  hours rather than days. Removing a `--rcan-principal` takes a restart,
  which ends every session anyway.
- Keep principal keys apart from node keys, on the operator's machine.
  `irl key` stores them readable by this user only.

### Pulls

Pulling a ticket makes the media relay dial the ticket's publisher, so it is
a right of its own. A chain needs `read` and `use` on the ticket's path,
which `irl rcan mint --pull` grants. A JWT pulls only with
`--auth-key-pulls`, and then wherever it reads, since its claims have no pull
right of their own.

`--open-pulls` lets every session that the media relay admits to read a
ticket's path pull it instead. On an open media relay that is anyone. On a
private one it is token holders, plus sessions without a token whose public
prefixes reach `live/` or `rooms/`, which the media relay warns about.

## Put it on the internet

The browser connection needs a certificate the browser trusts, or a page
served over plain `http://` that pins the self-signed one. Plain HTTP also
carries the page and its certificate pin, so on a private media relay a
browser's token is only as safe as the network. The media relay warns about
this when the viewer listens beyond loopback. A page on `https://` cannot
pin the certificate, and browsers refuse the self-signed one. The media
relay cannot load a certificate of your own yet. Until it can:

- Serve the viewer to people on a network you control over `http://`, as the
  media relay does by default.
- Or let publishers attach a relay link over `https://` to a moq-relay that
  has a real certificate, and send browsers there. That media relay cannot pull
  tickets over iroh.

## Checklist

Before you expose a media relay:

- Make it private: pass `--auth-key`, `--rcan-principal` or both. An open
  media relay serves every broadcast to anyone who reaches it.
- Check the startup line. It lists what sessions with and without a token
  get.
- Do not use `--open-pulls` unless the public prefixes stay out of `live/`
  and `rooms/`.
- Keep the private JWK, principal keys and the iroh secret key private, and
  back up the iroh key.
- Issue short-lived tokens, and give viewers links with `#jwt=`, not
  `?jwt=`.
- Calls and rooms publish to a set of peers, and never reach a media relay.
  Only broadcasts with the `Granted` audience do. Do not put a media relay's
  endpoint id in a `Peers` set: a media relay that pulls such a broadcast
  serves it to everyone it admits.

## Where to go next

- [Watch in a browser](browsers.md)
- [Publish through a media relay](publish-through-relay.md)
- [Use tokens](../advanced/tokens.md#on-the-media-relay)
- [Peer-to-peer and the media relay](../internals/p2p-relay.md) explains pulls.
