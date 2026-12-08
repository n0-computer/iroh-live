# moq-transport-iroh

[Media over QUIC](https://moq.dev/) sessions over [iroh](https://github.com/n0-computer/iroh)
connections. It turns an iroh connection into a `moq_net::Session` and knows
nothing about nodes, routes or publications.

Use it when you want plain MoQ over iroh, for example a media relay that runs
moq-net's server itself, or a client that needs no route table. For a peer that
publishes and subscribes at paths, use [`iroh-live-node`](../iroh-live-node),
which is built on this crate.

## What is in it

- `Transport`: moq-net's poll transport (`moq_net::transport::poll::Session`)
  implemented on the iroh connection and its streams. `Transport::connect`
  dials a peer, and `Transport::new` wraps a connection that is already open,
  accepted or dialed with iroh's connect options. Both check the negotiated
  ALPN. Hand the transport to
  `moq_net::Client::connect` or `moq_net::Server::handshake`. MoQ runs on
  raw QUIC, so the request path and any token travel in the MoQ SETUP.
- `ALPN`, `alpns()`, `HANDSHAKE_TIMEOUT`: the protocol identifiers to mount a
  handler under, newest MoQ version first.

```rust,no_run
use moq_transport_iroh::Transport;

# async fn run(endpoint: iroh::Endpoint, peer: iroh::EndpointId) -> Result<(), Box<dyn std::error::Error>> {
// `endpoint` is a bound `iroh::Endpoint`.
let transport = Transport::connect(&endpoint, peer).await?;
let (session, driver) = moq_net::Client::new()
    .connect(moq_net::clock::Instant::now(), transport)
    .await?;
# Ok(())
# }
```

`send_group` returns a `SendGroup`, which packs moq-net's group priority and
each stream's order within its group into iroh's stream urgency. The heads of
equal-priority groups share one urgency, and noq sends streams of one urgency
round robin while they are incremental, which every send stream here is, so
they share the bytes. The `SendGroup` docs and `docs/internals/transport.md`
describe the mapping.
`probe` and `receive_window` return `None`: iroh's
congestion controller takes no probe target, and iroh does not report its
receive windows. `export_keying_material` derives 32 bytes from the
connection's TLS secrets, the same bytes at both ends of one session.

See `iroh-live-relay/src/iroh_sessions.rs` for the server side.

The endpoint preset tuned for MoQ (`MoqPreset`, BBR3 congestion control) and
the link statistics live in [`iroh-live-node`](../iroh-live-node), which builds
on this crate.

## Features

None.
