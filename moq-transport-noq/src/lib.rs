//! MoQ sessions over noq connections.
//!
//! [`Transport`] implements moq-net's poll transport on a plain
//! [noq](https://docs.rs/noq) connection, for peers that dial a socket
//! address. noq negotiates ALPN in its TLS config, so [`client_config`] and
//! `server_config` build configs that offer the MoQ ALPNs. [`SendGroup`] packs
//! moq-net's priorities into noq's stream urgency.
//!
//! Raw QUIC has no request URI, so the request path and any token travel in
//! the MoQ SETUP.
//!
//! ```no_run
//! # async fn run(roots: noq::rustls::RootCertStore, addr: std::net::SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
//! use moq_transport_noq::{Transport, client_config};
//!
//! let endpoint = noq::Endpoint::client("[::]:0".parse()?)?;
//! endpoint.set_default_client_config(client_config(roots)?);
//! let transport = Transport::connect(&endpoint, addr, "relay.example.com").await?;
//! let (session, driver) = moq_net::Client::new()
//!     .connect(moq_net::clock::Instant::now(), transport)
//!     .await?;
//! # drop((session, driver));
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod alpn;
mod config;
mod datagram;
mod error;
mod group;
mod stream;
mod transport;

/// The noq crate this one runs on, for an endpoint of the same version.
pub use noq;

#[cfg(feature = "platform-verifier")]
pub use self::config::client_config_with_platform_verifier;
#[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
pub use self::config::{server_config, server_config_with_alpns};
pub use self::{
    alpn::{ALPN, alpns, dial_alpns, dial_versions},
    config::{client_config, client_config_with_alpns},
    datagram::AppDatagrams,
    error::{Error, TransportError},
    group::SendGroup,
    stream::{RecvStream, SendStream},
    transport::{HANDSHAKE_TIMEOUT, Metrics, Transport},
};
