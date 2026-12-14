//! MoQ sessions over iroh connections.
//!
//! [`Transport`] implements moq-net's poll transport on an iroh connection:
//! [`Transport::connect`] dials a peer and [`Transport::new`] wraps an open
//! connection, and both check the negotiated ALPN. Streams, send groups and
//! ALPNs are those of `moq-transport-noq`, since iroh runs on noq.
//!
//! Raw QUIC has no request URI, so the request path and any token travel in
//! the MoQ SETUP.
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
mod transport;

pub use moq_transport_noq::{
    ALPN, HANDSHAKE_TIMEOUT, RecvStream, SendGroup, SendStream, TransportError, alpns, dial_alpns,
    dial_versions,
};

pub use self::{error::Error, transport::Transport};
