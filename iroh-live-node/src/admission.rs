//! Admission: who gets a session, and what it may do once it has one.

use std::sync::Arc;

use iroh::{EndpointId, endpoint::Connection};
/// What a session may subscribe to from this node, and publish into it.
///
/// See [`moq_ext_access::Grant`].
pub use moq_ext_access::Grant;
/// What a peer asked for when it opened a session.
pub use moq_ext_access::SessionRequest;
use moq_net::{SessionError, auth::Token};
use n0_error::e;
use tracing::{debug, info};

use crate::{
    Direction, Error,
    handshake::{SessionParts, authorize_direct, node_id, subscriber},
    node::Shared,
    policy::{Authorization, Event, PeerRequest, Rejection},
    state::{SessionKind, served},
    transport::{self, HANDSHAKE_TIMEOUT},
};

/// How to dial a peer with [`Node::connect_with`](crate::Node::connect_with).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ConnectOptions {
    /// A token to present, sent in the MoQ SETUP and as `?jwt=` in the setup path.
    ///
    /// The accepting node reads it as [`SessionRequest::token`]. Its `Debug`
    /// shows only its length.
    pub token: Option<Token>,
    /// The path the SETUP requests, without a query.
    ///
    /// The accepting node reads it as [`SessionRequest::path`]. `None` requests
    /// the root.
    pub path: Option<String>,
    /// The cost added to every route learned over this link.
    ///
    /// `None` keeps moq's default of one.
    pub cost: Option<u64>,
    /// Whether to dial as a forwarder, which carries what it reads on to others.
    ///
    /// The SETUP path then names [`FORWARDER_ROLE`](moq_ext_access::FORWARDER_ROLE),
    /// and the peer offers on the session only what a forwarder may carry:
    /// its `Granted` publications, and those of the peer groups that list
    /// this node with forwarding on, never a `Peers` one. A forwarder session
    /// is separate from the plain session with the same peer.
    pub forwarder: bool,
    /// iroh's options for the QUIC dial.
    ///
    /// Set a transport config here to dial with another
    /// [`Congestion`](crate::Congestion) controller. The default keeps the
    /// endpoint's transport config, which runs BBR3 under
    /// [`MoqPreset`](crate::MoqPreset). It applies to a direct dial only: a
    /// session that already exists keeps its connection, so close it first to
    /// dial again with other options. A relay link ignores it.
    pub quic: iroh::endpoint::ConnectOptions,
}

impl ConnectOptions {
    /// Returns these options with `token` presented to the peer.
    ///
    /// The token reaches the peer only on a new session. A connect shares the
    /// peer's live session, or a dial to it in flight, whatever token either
    /// presents, as [`Node::connect_with`](crate::Node::connect_with) says.
    #[must_use]
    pub fn with_token(mut self, token: Token) -> Self {
        self.token = Some(token);
        self
    }

    /// Returns these options with `path` requested in the SETUP.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Returns these options with `cost` added to every route learned over the link.
    #[must_use]
    pub fn with_cost(mut self, cost: u64) -> Self {
        self.cost = Some(cost);
        self
    }

    /// Returns these options dialing as a forwarder or not.
    ///
    /// See [`forwarder`](Self::forwarder).
    #[must_use]
    pub fn with_forwarder(mut self, forwarder: bool) -> Self {
        self.forwarder = forwarder;
        self
    }

    /// Returns these options with iroh's `quic` options for the dial.
    #[must_use]
    pub fn with_quic(mut self, quic: iroh::endpoint::ConnectOptions) -> Self {
        self.quic = quic;
        self
    }
}

/// Admits one incoming connection if the policy does, for the protocol handler.
///
/// A peer that sends [`FORWARDER_ROLE`](moq_ext_access::FORWARDER_ROLE) in
/// its SETUP path opens a forwarder session. An older peer never sends it,
/// and opens a plain one.
pub(crate) async fn accept(shared: &Arc<Shared>, connection: Connection) -> Result<(), Error> {
    if shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let peer = connection.remote_id();
    let transport = transport::Transport::new(connection.clone())?;
    let opened = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        moq_net::Server::new().handshake(moq_net::clock::Instant::now(), transport),
    )
    .await;
    let handshake = match opened {
        Ok(opened) => opened.map_err(|source| e!(Error::Moq { source }))?,
        Err(_) => {
            debug!(peer = %peer.fmt_short(), "no session setup in time");
            return Err(e!(Error::Moq {
                source: moq_net::Error::Timeout
            }));
        }
    };
    let request = SessionRequest::from_handshake(&handshake);
    let kind = match request.is_forwarder() {
        true => SessionKind::ForwarderAccepted,
        false => SessionKind::Plain,
    };
    debug!(peer = %peer.fmt_short(), path = request.path(), ?kind, "session requested");
    let decided = tokio::select! {
        decided = authorize(shared, peer, &request, Direction::Accepted) => decided,
        _ = shared.shutdown.cancelled() => {
            handshake.close(SessionError::Cancel.into());
            return Err(e!(Error::ShutDown));
        }
    };
    let (authorization, reauthorized) = match decided {
        Ok(decided) => decided,
        Err(rejection) => {
            info!(
                peer = %peer.fmt_short(),
                reason = rejection.reason(),
                code = %rejection.code(),
                "the policy rejected the session",
            );
            handshake.close(rejection.code().clone().into());
            return Err(e!(Error::Rejected { source: rejection }));
        }
    };
    if shared.shutdown.is_cancelled() {
        handshake.close(SessionError::Cancel.into());
        return Err(e!(Error::ShutDown));
    }
    info!(peer = %peer.fmt_short(), grant = ?authorization.grant, "admitting session");
    let auth = handshake.auth();
    authorize_direct(shared, &auth, peer, kind, &authorization.grant);
    let handshake = handshake
        .with_publisher(served(&shared.table))
        .with_peer_node(node_id(&peer))
        .with_subscriber(subscriber(shared, kind, &peer));
    let (moq, driver) = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake.ok())
        .await
        .map_err(|_| {
            e!(Error::Moq {
                source: moq_net::Error::Timeout
            })
        })?
        .map_err(|source| e!(Error::Moq { source }))?;
    let parts = SessionParts {
        peer,
        kind,
        connection,
        direction: Direction::Accepted,
        authorization,
        reauthorized,
        request,
        moq,
        driver,
        auth,
    };
    shared.register(parts).await?;
    Ok(())
}

/// Decides a new session with `peer`, opened in `direction`.
///
/// Returns the authorization and the count of `Node::reauthorize` calls
/// before the decision started, which the session compares when it
/// registers.
pub(crate) async fn authorize(
    shared: &Shared,
    peer: EndpointId,
    request: &SessionRequest,
    direction: Direction,
) -> Result<(Authorization, u64), Rejection> {
    let reauthorized = shared.state.lock().expect("poisoned").reauthorized;
    let request = PeerRequest::new(peer, request.clone(), Event::Connect).with_direction(direction);
    Ok((decide(shared, &request).await?, reauthorized))
}

/// Asks the node's policy about `request`, within [`NodeConfig::decide_timeout`].
///
/// See [`decide_within`](moq_ext_access::policy::decide_within) for what it
/// rejects on its own.
///
/// [`NodeConfig::decide_timeout`]: crate::NodeConfig::decide_timeout
pub(crate) async fn decide(
    shared: &Shared,
    request: &PeerRequest,
) -> Result<Authorization, Rejection> {
    moq_ext_access::policy::decide_within(&*shared.policy, request, shared.decide_timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_options_debug_hides_the_token() {
        let options = ConnectOptions::default().with_token("secret.jwt".parse().expect("a token"));
        let debug = format!("{options:?}");
        assert!(!debug.contains("secret"), "{debug}");
    }
}
