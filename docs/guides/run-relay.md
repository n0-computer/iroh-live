# Run a media relay

This page runs `iroh-live-relay` for others to use. For a first try on one
machine, [Watch in a browser](browsers.md) is enough. The
[`iroh-live-relay` reference](../reference/relay.md) lists every flag.

## In short

```sh
cargo build --release -p iroh-live-relay
./target/release/iroh-live-relay --auth-key public.jwk   # private: token holders only
```

## Start it

```sh
cargo build --release -p iroh-live-relay
./target/release/iroh-live-relay --auth-key public.jwk
```

The media relay needs an access setting, and refuses to start without one.
[Choose an access mode](#choose-an-access-mode) below makes the key file and
picks the flags. It prints its endpoint id, which publishers pass to `irl publish --relay`,
its access mode, and the address of its web viewer. It logs at `info` unless
`RUST_LOG` says otherwise.

Open these ports:

- UDP 4443 for WebTransport, the browsers' connection.
- TCP 4443 for the web viewer, over plain HTTP.
- Outgoing UDP for the media relay's iroh endpoint. It needs no fixed incoming
  port, since iroh punches through NAT and falls back to an iroh relay.

Keep the secret key. It lives in `$IROH_LIVE_RELAY_DATA/iroh_secret_key`, or
under the platform's data directory, and it fixes the media relay's endpoint
id. Back it up, and set `IROH_LIVE_RELAY_DATA` to a persistent volume in a
container. A new key means a new endpoint id, which every publisher has to
learn again.

## Choose an access mode

The media relay starts only with an access setting. Any `--auth-*` or
`--rcan-*` flag makes it *private*, so a session gets what its token grants,
or the public prefixes without one. `--auth-open` makes it *open* instead:
anyone who reaches it reads every broadcast on it, and it warns about this at
every start. Use that on your own machine or a trusted network only. The [access rules](../reference/relay.md#access) say exactly
what each session gets, and the startup line says which mode the media relay
runs in.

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

# Private, and an iroh client whose JWT may publish somewhere also publishes
# at its own paths, so one shared member token, such as one signed with
# --publish members --subscribe '', serves every member. A read-only JWT
# adds no own paths, as anyone it reaches can present it.
iroh-live-relay --auth-key public.jwk --auth-own-paths tokens

# A public area: anyone watches demo/, and only token holders read the rest
# and publish.
iroh-live-relay --auth-key public.jwk --auth-public-subscribe demo

# Anyone may push at their own iroh paths, and only members watch.
iroh-live-relay --auth-key public.jwk --auth-own-paths everyone

# iroh members only, with rcan chains that the team key issues.
iroh-live-relay --rcan-principal <TEAM_KEY> --auth-own-paths tokens

# Members with a JWT may also have the media relay pull tickets they read.
iroh-live-relay --auth-key public.jwk --open-pulls
```

Give browsers JWTs and iroh clients rcan chains: a chain is bound to the
client's key, and a JWT is not.
[Use tokens](../advanced/tokens.md#on-the-media-relay) shows how clients
present a token, and how to issue rcan chains with `irl rcan`.

### From a config file

`--config <PATH>` reads the same settings from a TOML file. The auth
settings go in an `[auth]` table, and an unknown key is an error. A flag on
the command line replaces the file's value, so `iroh-live-relay --config
relay.toml --max-session 1h` keeps everything else from the file. This file
runs a private media relay for a team. Browsers present JWTs, and members'
iroh clients present rcan chains from the team key. A chain may have the
media relay pull tickets, and anyone may watch `demo/`:

```toml
[auth]
# The public key that `moq auth generate` wrote, for JWTs.
key = "/etc/iroh-live-relay/public.jwk"
# Chain holders, and JWT holders that publish, also publish at their own
# paths.
own_paths = "tokens"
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

## Put it on the internet

The browser connection needs a certificate the browser trusts, or a page
served over plain `http://` that pins the self-signed one. Plain HTTP also
carries the page and its certificate pin, so on a private media relay a
browser's token is only as safe as the network. The media relay warns about
this when the viewer listens beyond loopback.

On the internet, give the media relay a certificate for its host name. It
gets one from Let's Encrypt itself with `--tls-acme`:

```sh
export IROH_LIVE_RELAY_DATA=/var/lib/iroh-live-relay
iroh-live-relay --bind '[::]:443' --auth-key keys.jwk \
  --tls-acme relay.example.com --tls-acme-contact ops@example.com
```

Point the domain's DNS at the host and open UDP and TCP 443 first. Let's
Encrypt checks that the media relay holds the domain by connecting to TCP
port 443 of the domain, and the media relay answers on its HTTPS listener,
which shares the `--bind` port. The check never runs over QUIC, so TCP 443
has to reach the media relay even though browsers then use UDP. Behind a NAT
or a load balancer, forward TCP 443 to the HTTPS listener without
terminating TLS there. The media relay warns at startup if its HTTPS
listener is not on port 443.

The first certificate arrives within seconds to a minute, and the log says
`serving a new certificate`. The media relay renews it before it expires and
keeps it, with the ACME account key, in `acme/` under
`IROH_LIVE_RELAY_DATA`, so a restart does not order a new one. Keep that
directory on a persistent volume: Let's Encrypt allows only a few new
certificates per week for the same domains.

To try a setup first, add `--tls-acme-staging` and a scratch
`--tls-acme-cache`. Let's Encrypt's staging CA has far higher rate limits,
and browsers do not trust its certificates, so drop both flags once the
certificate arrives.

A certificate from elsewhere, such as one that certbot renews, works too:

```sh
iroh-live-relay --bind '[::]:443' --auth-key keys.jwk \
  --tls-cert /etc/letsencrypt/live/relay.example.com/fullchain.pem \
  --tls-key /etc/letsencrypt/live/relay.example.com/privkey.pem
```

The media relay reads both files again when they change, so a renewal needs
no restart.

Either way, the viewer is then at `https://relay.example.com/`, and
WebTransport on UDP 443 presents the same certificate. Open UDP and TCP 443.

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
- Issue short-lived tokens and device links, hours rather than days. Tokens
  must expire within `--max-token-lifetime`, 30 days by default.
- Keep principal keys apart from node keys, on the operator's machine.
- Calls and rooms publish to a set of peers, and never reach a media relay.
  Only broadcasts with the `Granted` audience do. Do not put a media relay's
  endpoint id in a `Peers` set: a media relay that pulls such a broadcast
  serves it to everyone it admits.

## Where to go next

- [Watch in a browser](browsers.md)
- [Publish through a media relay](publish-through-relay.md)
- [Use tokens](../advanced/tokens.md#on-the-media-relay)
- [Peer-to-peer and the media relay](../internals/p2p-relay.md) explains pulls.
