//! MoQ sessions over iroh connections.
//!
//! Everything needed to turn an iroh connection into a [`moq_net::Session`],
//! and nothing about nodes, routes or publications:
//!
//! - [`Transport`] implements moq-net's poll transport on an iroh connection.
//!   [`Transport::connect`] dials a peer, and [`Transport::new`] wraps a
//!   connection that is already open, accepted or dialed. Both check the
//!   negotiated ALPN. Hand the transport to [`moq_net::Client::connect`] or
//!   [`moq_net::Server::handshake`].
//! - [`SendGroup`] is moq-net's send group on iroh: it packs a group's
//!   priority and its streams' orders into iroh's stream urgency, so
//!   equal-priority subscriptions share the bytes.
//! - [`ALPN`], [`alpns`], [`dial_alpns`] and [`HANDSHAKE_TIMEOUT`] are the protocol
//!   identifiers to dial and mount a handler with, and the bound on a
//!   session's setup.
//!
//! MoQ runs on raw QUIC. Raw QUIC has no request URI, so the request path and
//! any token travel in the MoQ SETUP.
//!
//! ```no_run
//! use iroh::EndpointId;
//! use moq_transport_iroh::Transport;
//!
//! # async fn run(endpoint: iroh::Endpoint, peer: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
//! let transport = Transport::connect(&endpoint, peer).await?;
//! let (session, driver) = moq_net::Client::new()
//!     .connect(moq_net::clock::Instant::now(), transport)
//!     .await?;
//! # drop((session, driver));
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod error;
mod group;
mod stream;
mod transport;

use std::time::Duration;

pub use self::{
    error::{Error, TransportError},
    group::SendGroup,
    stream::{RecvStream, SendStream},
    transport::Transport,
};

/// How long a connection may take to open its MoQ session, dialed or accepted.
///
/// Without a bound, a peer that never sends its setup holds a task for as long
/// as the connection lives.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The newest MoQ version a dial offers: moq-lite-06.
///
/// A server accepts every ALPN in [`alpns`], moq-lite-07 included, but a dial
/// stays on moq-lite-06. On moq-lite-07 the dialing side closes its own session
/// when its origin announces a broadcast outside the publish grant the peer
/// answered its credential with. A node serves every publication a peer may
/// read and leaves it to the peer to take what it accepts, so a viewer that
/// lets the node publish nothing, or a media relay whose token covers fewer
/// paths, would end the session. Dials move to moq-lite-07 once a session
/// announces only what the peer's grant covers.
pub const ALPN: &[u8] = b"moq-lite-06";

/// Returns every ALPN a server accepts, newest MoQ version first.
///
/// Mount a protocol handler under all of them, in this order: TLS picks the
/// first of the server's ALPNs that the client offers.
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
/// These are the versions of [`dial_alpns`], so a moq-tokio client stays on
/// the same versions as an iroh dial.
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
