# iroh-live-relay

The media relay: a server that serves iroh-live broadcasts to browsers
over WebTransport, and to iroh nodes.

Browsers cannot speak iroh. The media relay accepts WebTransport sessions from
browsers and iroh sessions from iroh-live nodes, and serves both from one
moq-relay cluster. A publisher pushes its broadcasts with a relay link, or the
media relay pulls a broadcast from its publisher when a session names its ticket.

## Running

```sh
cargo run -p iroh-live-relay -- --open-pulls
```

Then open `http://localhost:4443/?name=<TICKET>`, over `http`, not `https`.
`--open-pulls` lets any session make the media relay pull a ticket, which suits a
media relay on your own machine only.

By default, anyone may connect and read every broadcast on the media relay.
`--auth-key` changes what sessions with a valid JWT may do, and takes
nothing from sessions without one. Read
[Run a media relay](../docs/guides/run-relay.md) before you expose a
media relay.

## Documentation

- [Watch in a browser](../docs/guides/browsers.md): watching and publishing from a
  browser, browser support, and the web client in `web/`.
- [Media relay flags](../docs/reference/cli.md#the-media-relay-iroh-live-relay): flags, access rules, pulls,
  ports, HTTP endpoints and the key file.
- [Peer-to-peer and the media relay](../docs/internals/p2p-relay.md): how pulls
  start, share and end their upstream sessions.

A binary that embeds the media relay calls `iroh_live_relay::run` with a `Config`,
whose `iroh_policy` and `pull_limits` have no command line flags.
