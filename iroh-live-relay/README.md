# iroh-live-relay

The media relay: a server that serves iroh-live broadcasts to browsers
over WebTransport, and to iroh nodes.

Browsers cannot speak iroh. The media relay accepts WebTransport sessions from
browsers and iroh sessions from iroh-live nodes, and serves both from one
moq-relay cluster. A publisher pushes its broadcasts with a relay link, or the
media relay pulls a broadcast from its publisher when a session names its ticket.

## Running

```sh
cargo run -p iroh-live-relay -- --auth-open --auth-open-pulls --bind 127.0.0.1:4443
```

Then open `http://localhost:4443/?name=<TICKET>`, over `http`, not `https`.
`--auth-open-pulls` lets any session the media relay admits to read a ticket's
path make it pull that ticket. On this open media relay that is every
session, which suits a media relay on your own machine only.

The media relay needs an access setting, and refuses to start without one.
`--auth-open` makes it open: anyone may connect and read every broadcast on
it, and it says so at startup. Any other `--auth-*` or `--rcan-*` flag,
`--auth-open-pulls` aside, makes it private, so only token holders read, and
sessions without a token get only the `--auth-public-*` prefixes. Read
[Run a media relay](../docs/guides/run-relay.md) before you expose a
media relay.

## Documentation

- [Watch in a browser](../docs/guides/browsers.md): watching and publishing from a
  browser, browser support, and the web client in `web/`.
- [Media relay flags](../docs/reference/relay.md): flags, access, pulls,
  ports, HTTP endpoints and the key file.
- [Peer-to-peer and the media relay](../docs/internals/p2p-relay.md): how pulls
  start, share and end their upstream sessions.

An application that embeds the media relay binds it on its own endpoint
with `Relay::bind`, mounts it on the endpoint's router next to its own
protocols, and runs it. `Access::set_iroh_policy` replaces the policy for
iroh clients. See [Embedding](../docs/reference/relay.md#embedding).
