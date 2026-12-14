# moq-transport-noq

[Media over QUIC](https://moq.dev/) sessions over plain [noq](https://github.com/n0-computer/noq)
connections, for MoQ peers that dial a socket address and authenticate with
certificates, such as a media relay on the internet.
[`moq-transport-iroh`](../moq-transport-iroh) builds on its streams and send
groups.

- `Transport`: moq-net's poll transport on a noq connection.
  `Transport::connect` dials with the endpoint's default client config,
  `Transport::connect_with` with another, and `Transport::new` wraps an open
  connection. All check the negotiated ALPN.
- `client_config` and `server_config`: noq negotiates ALPN in its TLS
  config, so these build configs that offer `ALPN`, moq-lite-07, the only MoQ
  version the transport speaks. `versions()` names it for a client that dials
  another way.
- `Transport::with_app_datagrams`: hands the datagrams a filter picks to the
  application instead of moq-net.
- `SendGroup`: packs moq-net's group priority and stream order into noq's
  stream urgency.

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

## Features

- `crypto-aws-lc-rs` (default), `crypto-ring`, `crypto-rind`: the rustls
  backend of the configs. aws-lc-rs wins over ring and both over rind, and
  aws-lc-rs and ring offer post-quantum key exchange first. With none on,
  `client_config` uses the provider the process installed. `server_config`
  needs ring or aws-lc-rs for noq's retry tokens, which noq derives with ring
  whenever ring is on.
- `platform-verifier`: `client_config_with_platform_verifier`, which trusts
  the operating system's roots.
- `runtime-tokio`: noq's tokio runtime, for `noq::Endpoint::client` and
  `noq::Endpoint::server`.
