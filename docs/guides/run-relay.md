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

# A public area: anyone watches demo/, and only token holders read the rest
# and publish.
iroh-live-relay --auth-key public.jwk --auth-public-subscribe demo

# Anyone may push at their own iroh paths, and only members watch.
iroh-live-relay --auth-key public.jwk --auth-own-paths everyone

# iroh members only, with rcan chains that the team key issues.
iroh-live-relay --rcan-principal <TEAM_KEY>

# Members with a JWT may also have the media relay pull tickets they read.
iroh-live-relay --auth-key public.jwk --open-pulls
```

Give browsers JWTs and iroh clients rcan chains: a chain is bound to the
client's key, and a JWT is not.
[Use tokens](../advanced/tokens.md#on-the-media-relay) shows how clients
present a token, and how to issue rcan chains with `irl rcan`.

## Put it on the internet

The browser connection needs a certificate the browser trusts, or a page
served over plain `http://` that pins the self-signed one. Plain HTTP also
carries the page and its certificate pin, so on a private media relay a
browser's token is only as safe as the network. The media relay warns about
this when the viewer listens beyond loopback. A page on `https://` cannot
pin the certificate, and browsers refuse the self-signed one. The media
relay cannot load a certificate of your own yet. Until it can:

- Serve the viewer to people on a network you control over `http://`, as the
  media relay does by default. A plain `http://` page from another machine
  has no WebTransport, since it is not a secure context, so it falls back
  to `ws://`, where the media relay refuses a token: such a viewer reads the
  public area only, and with a token connects from the media relay's own
  machine only.
- Or put a TLS proxy with a real certificate in front of the HTTP port, and
  bind that port to loopback with `--http-bind 127.0.0.1:8080`, which keeps
  the WebSocket fallback on. Browsers load the page over `https://` and
  connect over `wss://` through the proxy, token included, with more
  latency under loss than WebTransport. A proxy on another machine needs
  `--websocket on`, since the media relay otherwise refuses tokens from
  there.
- Or let publishers attach a relay link over `https://` to a moq-relay that
  has a real certificate, and send browsers there. A moq-relay cannot pull
  tickets over iroh.

## Checklist

Before you expose a media relay:

- Make it private: pass `--auth-key`, `--rcan-principal` or both. An open
  media relay serves every broadcast to anyone who reaches it.
- Check the startup line and its warnings.
- Do not use `--open-pulls` unless the public prefixes stay out of `live/`
  and `rooms/`.
- Keep the private JWK, principal keys and the iroh secret key private, and
  back up the iroh key.
- Issue short-lived tokens and device links, hours rather than days, and
  give viewers links with `#jwt=`, not `?jwt=`. Tokens must expire within
  `--max-token-lifetime`, 30 days by default.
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
