//! MoQ sessions over noq connections.
//!
//! Everything needed to turn a plain [noq](https://docs.rs/noq) QUIC
//! connection into a [`moq_net::Session`], the sibling of
//! `moq-transport-iroh` for peers that dial by socket address:
//!
//! - [`Transport`] implements moq-net's poll transport on a noq connection.
//!   [`Transport::connect`] dials an address, and [`Transport::new`] wraps a
//!   connection that is already open, accepted or dialed. Both check the
//!   negotiated ALPN. Hand the transport to [`moq_net::Client::connect`] or
//!   [`moq_net::Server::handshake`].
//! - [`client_config`] and [`server_config`] build noq configs that offer the
//!   MoQ ALPNs, since noq negotiates ALPN in its TLS config rather than per
//!   dial.
//! - [`SendGroup`] is moq-net's send group on noq: it packs a group's
//!   priority and its streams' orders into noq's stream urgency, so
//!   equal-priority subscriptions share the bytes.
//! - [`ALPN`], [`alpns`], [`dial_alpns`] and [`HANDSHAKE_TIMEOUT`] are the
//!   protocol identifiers to dial and accept with, and the bound on a
//!   session's setup.
//!
//! MoQ runs on raw QUIC. Raw QUIC has no request URI, so the request path and
//! any token travel in the MoQ SETUP.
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

mod config;
mod datagram;
mod error;
mod group;
mod stream;
mod transport;

use std::time::Duration;

/// The noq crate this one runs on, for an endpoint of the same version.
pub use noq;

#[cfg(feature = "platform-verifier")]
pub use self::config::client_config_with_platform_verifier;
#[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
pub use self::config::{server_config, server_config_with_alpns};
pub use self::{
    config::{client_config, client_config_with_alpns},
    datagram::AppDatagrams,
    error::{Error, TransportError},
    group::SendGroup,
    stream::{RecvStream, SendStream},
    transport::{Metrics, Transport},
};

/// How long a connection may take to open its MoQ session, dialed or accepted.
///
/// Without a bound, a peer that never sends its setup holds a task for as long
/// as the connection lives.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The newest MoQ version a dial offers: moq-lite-06.
///
/// A server accepts every ALPN in [`alpns`], moq-lite-07 included. On
/// moq-lite-07 the dialing side closes its own session when its origin
/// announces a broadcast outside the peer's publish grant, so a client that
/// publishes more than its token covers would end the session.
pub const ALPN: &[u8] = b"moq-lite-06";

/// Returns every ALPN a server accepts, newest MoQ version first.
///
/// TLS picks the first of the server's ALPNs that the client offers, so a
/// server lists them in this order, as [`server_config`] does.
#[must_use]
pub fn alpns() -> Vec<&'static [u8]> {
    moq_net::ALPNS.iter().map(|alpn| alpn.as_bytes()).collect()
}

/// Returns the ALPNs a dial offers: [`ALPN`] and every older one, newest first.
#[must_use]
pub fn dial_alpns() -> Vec<&'static [u8]> {
    alpns()
        .into_iter()
        .skip_while(|alpn| *alpn != ALPN)
        .collect()
}

/// Returns the MoQ versions a dial offers, for a client that dials without [`Transport`].
///
/// These are the versions of [`dial_alpns`], so such a client stays on the
/// versions a [`Transport`] dial offers.
#[must_use]
pub fn dial_versions() -> Vec<moq_net::Version> {
    let alpns = dial_alpns();
    moq_net::Versions::default()
        .iter()
        .filter(|version| alpns.contains(&version.alpn().as_bytes()))
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dial_offers_moq_lite_06_and_older() {
        let dial = dial_alpns();
        assert_eq!(dial.first(), Some(&ALPN));
        assert!(!dial.contains(&b"moq-lite-07".as_slice()));
        assert!(alpns().contains(&b"moq-lite-07".as_slice()));
        let versions = dial_versions();
        assert!(
            versions
                .iter()
                .any(|version| version.alpn() == "moq-lite-06")
        );
        assert!(
            versions
                .iter()
                .all(|version| version.alpn() != "moq-lite-07")
        );
    }
}
