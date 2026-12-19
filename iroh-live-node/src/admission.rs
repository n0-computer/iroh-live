//! Admission: who gets a session, and what it may do once it has one.

use std::sync::{Arc, atomic::Ordering};

use iroh::{EndpointId, endpoint::Connection};
/// What a session may subscribe to from this node, and publish into it.
///
/// See [`moq_ext_access::Grant`].
pub use moq_ext_access::Grant;
/// What a peer asked for when it opened a session.
pub use moq_ext_access::SessionRequest;
use moq_net::{SessionError, auth::Token, origin};
use n0_error::e;
use tracing::{debug, info, warn};

use crate::{
    Direction, Error,
    handshake::{SessionParts, authorize_direct, node_id, peer_limits, subscriber},
    node::Shared,
    policy::{Event, PeerRequest, Rejection},
    state::served,
    transport::{self, HANDSHAKE_TIMEOUT},
};

/// How to dial a peer with [`Node::connect_with_opts`](crate::Node::connect_with_opts).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ConnectOpts {
    /// The token presented in the MoQ SETUP, set by [`with_token`](Self::with_token).
    pub(crate) token: Option<Token>,
    /// The cost added to every route learned over the link, set by [`with_cost`](Self::with_cost).
    pub(crate) cost: Option<u64>,
    /// iroh's options for the QUIC dial, set by [`with_quic`](Self::with_quic).
    pub(crate) quic: iroh::endpoint::ConnectOptions,
}

impl ConnectOpts {
    /// Returns these options with `token` presented to the peer in the MoQ SETUP.
    ///
    /// The accepting node reads it as [`SessionRequest::token`]. The token
    /// reaches the peer only on a new session: a connect that joins a live
    /// session or a dial in flight keeps that session's token (see
    /// [`Node::connect_with_opts`](crate::Node::connect_with_opts)).
    #[must_use]
    pub fn with_token(mut self, token: Token) -> Self {
        self.token = Some(token);
        self
    }

    /// Returns these options with `cost` added to every route learned over the link.
    ///
    /// Without one, moq's default of one applies.
    #[must_use]
    pub fn with_cost(mut self, cost: u64) -> Self {
        self.cost = Some(cost);
        self
    }

    /// Returns these options with iroh's `quic` options for the dial.
    ///
    /// Set a transport config here to dial with another
    /// [`Congestion`](crate::Congestion) controller. The default keeps the
    /// endpoint's transport config, which runs BBR3 under
    /// [`MoqPreset`](crate::MoqPreset). It applies to a direct dial only: a
    /// session that already exists keeps its connection, so close it first to
    /// dial again with other options. A relay link ignores it.
    #[must_use]
    pub fn with_quic(mut self, quic: iroh::endpoint::ConnectOptions) -> Self {
        self.quic = quic;
        self
    }
}

/// Admits one incoming connection if the policy does, for the protocol handler.
///
/// A peer that sends the media relay role in its SETUP path (see
/// [`MEDIA_RELAY_ROLE`](moq_ext_access::MEDIA_RELAY_ROLE)) opens a media relay
/// session, which sees only `Granted` publications. The role value older
/// peers send is accepted as well.
pub(crate) async fn accept(shared: &Arc<Shared>, connection: Connection) -> Result<(), Error> {
    if shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let peer = connection.remote_id();
    let transport = transport::Transport::new(connection.clone())?;
    let opened = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        moq_net::Server::new()
            .with_limits(peer_limits())
            .handshake(moq_net::clock::Instant::now(), transport),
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
    if shared.media_relay_role {
        // A peer that dials in is offered what its audiences allow, which a
        // node that passes on what it reads must never see.
        if shared.warned_refused_accept.swap(true, Ordering::Relaxed) {
            debug!(peer = %peer.fmt_short(), "a node in the media relay role refused an accepted session");
        } else {
            warn!(peer = %peer.fmt_short(), "a node in the media relay role refused an accepted session, do not mount it on a router");
        }
        let rejection = Rejection::new("a node in the media relay role accepts no sessions")
            .with_code(SessionError::Unauthorized);
        handshake.close(rejection.code().clone().into());
        return Err(e!(Error::Rejected { source: rejection }));
    }
    let request = SessionRequest::from_handshake(&handshake);
    let media_relay_role = request.is_media_relay();
    debug!(peer = %peer.fmt_short(), path = request.path(), media_relay_role, "session requested");
    let decided = tokio::select! {
        decided = authorize(shared, peer, &request, Direction::Accepted) => decided,
        _ = shared.shutdown.cancelled() => {
            handshake.close(SessionError::Cancel.into());
            return Err(e!(Error::ShutDown));
        }
    };
    let (grant, reauthorized) = match decided {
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
    info!(peer = %peer.fmt_short(), grant = ?grant, "admitting session");
    let auth = handshake.auth();
    authorize_direct(shared, &auth, peer, media_relay_role, &grant);
    let handshake = handshake
        .with_publisher(served(&shared.table, origin::Link::Peer))
        .with_peer_node(node_id(&peer))
        .with_subscriber(subscriber(shared));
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
        media_relay_role,
        connection,
        direction: Direction::Accepted,
        grant,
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
/// Returns the grant and the count of `Node::reauthorize` calls
/// before the decision started, which the session compares when it
/// registers.
pub(crate) async fn authorize(
    shared: &Shared,
    peer: EndpointId,
    request: &SessionRequest,
    direction: Direction,
) -> Result<(Grant, u64), Rejection> {
    let reauthorized = shared.state.lock().expect("poisoned").reauthorized;
    let request = PeerRequest::new(peer, request.clone(), Event::Connect).with_direction(direction);
    Ok((decide(shared, &request).await?, reauthorized))
}

/// Asks the node's policy about `request`, within [`NodeConfig::with_decide_timeout`].
///
/// See [`decide_within`](moq_ext_access::policy::decide_within) for what it
/// rejects on its own. A grant that publishes above a peer area is rejected
/// too, never cut, since no prefix set holds such a prefix without the area
/// beneath it.
///
/// [`NodeConfig::with_decide_timeout`]: crate::NodeConfig::with_decide_timeout
pub(crate) async fn decide(shared: &Shared, request: &PeerRequest) -> Result<Grant, Rejection> {
    let grant =
        moq_ext_access::policy::decide_within(&*shared.policy, request, shared.decide_timeout)
            .await?;
    if let Err(err) = shared
        .areas
        .cut_publish(Some(request.peer()), &grant.publish)
    {
        // Any peer can trigger this by dialing, so it warns once per node.
        if shared.warned_grant_above_area.swap(true, Ordering::Relaxed) {
            debug!(peer = %request.peer().fmt_short(), %err, "refusing a grant that publishes above a peer area");
        } else {
            warn!(peer = %request.peer().fmt_short(), %err, "refusing a grant that publishes above a peer area, which the policy must not return; later refusals log at debug");
        }
        return Err(Rejection::new(err.to_string()));
    }
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_options_debug_hides_the_token() {
        let options = ConnectOpts::default().with_token("secret.jwt".parse().expect("a token"));
        let debug = format!("{options:?}");
        assert!(!debug.contains("secret"), "{debug}");
    }
}
