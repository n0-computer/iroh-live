# moq-transport-iroh

[Media over QUIC](https://moq.dev/) sessions over [iroh](https://github.com/n0-computer/iroh)
connections. It turns an iroh connection into a `moq_net::Session` and knows
nothing about nodes, routes or publications. For a peer that publishes and
subscribes at paths, use [`iroh-live-node`](../iroh-live-node), which builds
on this crate and holds the MoQ endpoint preset and link statistics.

`Transport` implements moq-net's poll transport on an iroh connection.
`Transport::connect` dials a peer and `Transport::new` wraps an open
connection, and both check the negotiated ALPN. Hand the transport to
`moq_net::Client::connect` or `moq_net::Server::handshake`. Raw QUIC has no
request URI, so the request path and any token travel in the MoQ SETUP.

```rust,no_run
use moq_transport_iroh::Transport;

# async fn run(endpoint: iroh::Endpoint, peer: iroh::EndpointId) -> Result<(), Box<dyn std::error::Error>> {
let transport = Transport::connect(&endpoint, peer).await?;
let (session, driver) = moq_net::Client::new()
    .connect(moq_net::clock::Instant::now(), transport)
    .await?;
# Ok(())
# }
```

iroh runs on noq, so the streams, `SendGroup`, `ALPN`, `versions()` and
`HANDSHAKE_TIMEOUT` are those of [`moq-transport-noq`](../moq-transport-noq).
`SendGroup` packs moq-net's group priority and stream order into noq's stream
urgency, as `docs/internals/transport.md` describes. See
`iroh-live-relay/src/iroh_sessions.rs` for the server side.

The crate has no features.
