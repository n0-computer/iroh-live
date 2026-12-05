# Watch in a browser

A browser cannot dial an iroh endpoint: WebTransport gives a page a QUIC
connection but no endpoint, so there is no hole punching and no way to accept
a connection. The media relay speaks WebTransport to browsers and iroh to
nodes, and moves broadcasts between them. [iroh relays and media relays](../concepts/relays.md)
explains the model.

## In short

```sh
cargo run -p iroh-live-relay -- --auth-open --open-pulls --bind 127.0.0.1:4443   # a relay on this machine
irl publish                                                                    # then open http://localhost:4443/?name=<TICKET>
```

## Watch a broadcast in a browser

The media relay can *pull* a broadcast by its ticket: it dials the publisher
over iroh, and the publisher does nothing extra. For a media relay on your
own machine, open it with `--auth-open`, which lets anyone who reaches it read
every broadcast, and allow pulls with `--open-pulls`:

```sh
cargo run -p iroh-live-relay -- --auth-open --open-pulls --bind 127.0.0.1:4443
irl publish
```

Then open the media relay in a browser and paste the ticket, or link to it:

```text
http://localhost:4443/?name=<TICKET>
```

Use `http`, not `https`. TCP port 4443 serves the page over plain HTTP, and
the page pins the media relay's self-signed certificate for WebTransport on
UDP port 4443. The browser allows that only from an `http:` page. Opening
`https://localhost:4443` fails inside TLS, and Firefox then reports "SSL
received a record that exceeded the maximum permissible length".

Do not use `--auth-open` on a media relay that others can reach: anyone
could read every broadcast on it, and with `--open-pulls` make the media
relay dial any endpoint. Use `--auth-key` instead, which makes it private,
so only a session that may read the ticket's path makes it pull. Give
viewers a JWT that grants reading the ticket's path, in the URL's fragment,
on a page served over `https://`:

```text
https://relay.example/?name=<TICKET>#jwt=<TOKEN>
```

The viewer removes the token from the address bar and sends it only to the
media relay that served the page. It does not send a token from a plain
`http://` page on another machine, since such a page has no WebTransport,
and its WebSocket fallback would carry the token in clear. Opened without a
token, such a page reads a public area over the fallback. Behind a TLS
proxy the page is `https://`, and the viewer connects over the WebSocket
fallback as `wss://`, since the browser does not trust the media relay's
self-signed WebTransport certificate there. Browsers present JWTs only:
rcan chains are for iroh clients. See [Run a media relay](run-relay.md) and
[Use tokens](../advanced/tokens.md#on-the-media-relay).

## Push instead of pull

A publisher can push to the media relay instead, which needs no pull
permission:

```sh
irl publish --relay <RELAY_ENDPOINT_ID>
```

`irl publish` prints the path of the broadcast on the media relay,
`live/<publisher id>/<name>`. Open that path as the name:
`http://localhost:4443/?name=live/<publisher id>/hello`. The ticket works as
the name too: a session that may read the ticket's path, but not pull it,
reads what the publisher pushed there.

A ticket can hold a token for `irl watch`, see
[Tokens in a ticket](../advanced/tokens.md#tokens-in-a-ticket). A browser
takes the token from the fragment instead, so put the ticket without its
token in `?name=`. The media relay refuses a ticket with a token as the name,
since a path shows up in logs.
[Publish through a media relay](publish-through-relay.md) covers the Rust side.

## Publish from a browser

The media relay also serves a publish page, which publishes the browser's
camera and microphone under `anon/`, by default at `anon/hello`. A Rust node
reads it by attaching to the media relay and subscribing with `Reach::Relays`,
as [`iroh-live/examples/subscribe_test.rs`](../../iroh-live/examples/subscribe_test.rs)
does. `irl watch` cannot, since a ticket names an iroh publisher, and a
browser has no endpoint id.

## Browser support

The viewer prefers WebTransport, which Chromium and Firefox 153 or newer
offer. Other browsers, and networks that block UDP, fall back to WebSocket
on the same HTTP port, which carries the same session over TCP with more
latency under loss. Earlier Firefox versions allow only two concurrent
streams that the server opens
([bug 2046262](https://bugzilla.mozilla.org/show_bug.cgi?id=2046262)), so
`@moq/net` uses WebSocket there too.

The fallback is plain `ws://` unless a TLS proxy fronts the HTTP port. A
private media relay refuses a token on it from another machine, so there a
browser without WebTransport reads only the public area, and a private
media relay without a public area that listens beyond loopback serves no
fallback. See
[The WebSocket fallback](../reference/relay.md#the-websocket-fallback).

## The web client

The viewer and the publish page live in `iroh-live-relay/web`: two
TypeScript pages around the `@moq/watch` and `@moq/publish` elements, built
with Vite and embedded into the binary. To change them:

```sh
cd iroh-live-relay/web
npm ci
npm run dev    # dev server with hot reload
npm run build  # bundle for embedding, then rebuild the media relay
```

## Where to go next

- [Run a media relay](run-relay.md) before you expose a media relay.
- The [`iroh-live-relay` reference](../reference/relay.md) lists its flags.
