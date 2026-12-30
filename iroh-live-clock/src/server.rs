//! The time reference's side: answers each request with its shared time.

use iroh::{
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, RouterBuilder},
};
use tracing::debug;

use crate::{
    clock::SharedClock,
    wire::{ALPN, Reply, Request},
};

/// The protocol handler of a time reference.
///
/// Answers every request on [`ALPN`] with the time of its clock, which may
/// be a follower's: a new reference then keeps the shared time where it was.
#[derive(Debug, Clone)]
pub struct ClockServer {
    clock: SharedClock,
}

impl ClockServer {
    /// Creates a server that answers with the time of `clock`.
    #[must_use]
    pub fn new(clock: SharedClock) -> Self {
        Self { clock }
    }

    /// Returns the clock this server answers with.
    #[must_use]
    pub fn clock(&self) -> &SharedClock {
        &self.clock
    }

    /// Adds the server to `router` under [`ALPN`].
    pub fn mount(&self, router: RouterBuilder) -> RouterBuilder {
        router.accept(ALPN, self.clone())
    }
}

impl ProtocolHandler for ClockServer {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        // Datagrams keep each sample apart: a lost request costs one sample,
        // where a stream would retransmit it and add the wait to its delay.
        while let Ok(datagram) = connection.read_datagram().await {
            let received = self.clock.now_shared();
            let Some(request) = Request::decode(&datagram) else {
                debug!(len = datagram.len(), "dropped a malformed clock request");
                continue;
            };
            let reply = Reply {
                request,
                received,
                replied: self.clock.now_shared(),
            };
            if let Err(err) = connection.send_datagram(reply.encode()) {
                debug!(%err, "failed to answer a clock request");
            }
        }
        Ok(())
    }
}
