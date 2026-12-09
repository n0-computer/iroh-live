# moq-transport-noq

[Media over QUIC](https://moq.dev/) sessions over plain [noq](https://github.com/n0-computer/noq)
connections. It turns a noq connection into a `moq_net::Session`, the sibling
of [`moq-transport-iroh`](../moq-transport-iroh) for peers that dial a socket
address and authenticate with certificates instead of endpoint ids.

Use it when a MoQ peer speaks raw QUIC, for example a media relay on the
internet, or a server that accepts MoQ clients on a UDP port.

## What is in it

- `Transport`: moq-net's poll transport (`moq_net::transport::poll::Session`)
  implemented on the noq connection and its streams. `Transport::connect`
  dials an address with the endpoint's default client config,
  `Transport::connect_with` with a config of its own, and `Transport::new`
  wraps a connection that is already open, accepted or dialed. All check the
  negotiated ALPN. Hand the transport to `moq_net::Client::connect` or
  `moq_net::Server::handshake`. MoQ runs on raw QUIC, so the request path and
  any token travel in the MoQ SETUP.
- `client_config`, `server_config`: noq configs that offer the MoQ ALPNs.
  noq negotiates ALPN in its TLS config rather than per dial, so a client
  offers `dial_alpns()` and a server accepts `alpns()` through these.
  `client_config_with_alpns` and `server_config_with_alpns` offer the ALPNs
  you pass instead, such as `moq-lite-07` alone. Each config takes the QUIC
  transport config you set on it with noq's `transport_config`.
- `Transport::with_app_datagrams`: keeps the datagrams a filter picks from
  moq-net and returns their reader, `AppDatagrams`, for an application that
  sends datagrams of its own on the connection beside a MoQ version with
  datagram tracks. `Transport::connection` returns the noq connection to send
  them on.
- `ALPN`, `alpns()`, `dial_alpns()`, `HANDSHAKE_TIMEOUT`: the protocol
  identifiers, newest MoQ version first, and the bound on a session's setup.

```rust,no_run
use moq_transport_noq::{Transport, client_config, noq};

# async fn run(roots: moq_transport_noq::noq::rustls::RootCertStore, addr: std::net::SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
let endpoint = noq::Endpoint::client("[::]:0".parse()?)?;
endpoint.set_default_client_config(client_config(roots)?);
let transport = Transport::connect(&endpoint, addr, "relay.example.com").await?;
let (session, driver) = moq_net::Client::new()
    .connect(moq_net::clock::Instant::now(), transport)
    .await?;
# Ok(())
# }
```

`send_group` returns a `SendGroup`, which packs moq-net's group priority and
each stream's order within its group into noq's stream urgency, as
`moq-transport-iroh` does. The `SendGroup` docs describe the mapping.
`probe` and `receive_window` return `None`: noq's congestion controller takes
no probe target, and noq does not report its receive windows. The round trip
and congestion window in the metrics are those of the connection's first
path.

## Features

- `crypto-aws-lc-rs` (default), `crypto-ring`, `crypto-rind`: the rustls
  crypto backend of `client_config` and `server_config`. With more than one
  on, ring wins over aws-lc-rs and both over rind. With none on,
  `client_config` uses the provider the process installed. `server_config`
  needs ring or aws-lc-rs, which noq derives its retry tokens with.
- `platform-verifier`: `client_config_with_platform_verifier`, which trusts
  the operating system's roots.
- `runtime-tokio`: noq's tokio runtime, for `noq::Endpoint::client` and
  `noq::Endpoint::server`. The crate re-exports `noq`.
