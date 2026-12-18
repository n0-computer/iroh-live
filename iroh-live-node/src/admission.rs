//! Admission: who gets a session, and what it may do once it has one.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
};

use iroh::{
    EndpointId,
    endpoint::{Connection, WeakConnectionHandle},
};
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
    handshake::{SessionParts, authorize_direct, node_id, subscriber},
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
/// session, which sees only `Granted` publications.
pub(crate) async fn accept(shared: &Arc<Shared>, connection: Connection) -> Result<(), Error> {
    if shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let peer = connection.remote_id();
    // Taken before the handshake, which a peer may stall until its timeout. A
    // refusal is no error here, or the router would warn for each.
    let Ok(slot) = shared.slots.take(&connection) else {
        return Ok(());
    };
    let transport = transport::Transport::new(connection.clone())?;
    let opened = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        moq_net::Server::new()
            .with_limits(shared.session_limits)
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
        slot: Some(slot),
    };
    shared.register(parts).await?;
    Ok(())
}

/// Caps the sessions accepted at once, in total and per peer.
///
/// A [`Node`](crate::Node) holds one for the sessions it accepts, see
/// [`NodeConfig::with_max_sessions`](crate::NodeConfig::with_max_sessions).
/// An accept loop of your own, such as a media relay's, takes a slot for
/// each session it accepts. Clones share the slots.
#[derive(Debug, Clone)]
pub struct SessionSlots {
    total: usize,
    per_peer: usize,
    held: Arc<Mutex<HeldSlots>>,
}

/// The slots taken from one [`SessionSlots`].
#[derive(Debug, Default)]
struct HeldSlots {
    next: u64,
    /// The peer and the connection of each slot, by slot id.
    slots: HashMap<u64, (EndpointId, WeakConnectionHandle)>,
    /// Set once a refusal has warned.
    warned: bool,
}

impl SessionSlots {
    /// Creates slots for `total` sessions, of which one peer may hold `per_peer`.
    #[must_use]
    pub fn new(total: usize, per_peer: usize) -> Self {
        Self {
            total,
            per_peer,
            held: Default::default(),
        }
    }

    /// Takes a slot for the session on `connection`, or refuses it at a cap.
    ///
    /// Take it before the MoQ handshake and hold it until the session ends.
    /// A session whose connection is closing keeps its slot in the total until
    /// the slot drops, but no longer counts for its peer, so a peer that
    /// reconnects while its old session winds down is not refused.
    ///
    /// # Errors
    ///
    /// At either cap, closes `connection` with
    /// [`SessionError::TooManyRequests`] and returns the rejection. Any peer
    /// can cause one, so the first refusal warns and later ones log at debug:
    /// do not log them again at a higher level.
    pub fn take(&self, connection: &Connection) -> Result<SessionSlot, Rejection> {
        let peer = connection.remote_id();
        let mut held = self.held.lock().expect("poisoned");
        let open = |weak: &WeakConnectionHandle| {
            weak.upgrade()
                .is_some_and(|connection| connection.close_reason().is_none())
        };
        let full = if held.slots.len() >= self.total {
            Some("every session slot is taken")
        } else if held
            .slots
            .values()
            .filter(|(holder, weak)| *holder == peer && open(weak))
            .count()
            >= self.per_peer
        {
            Some("the peer holds every session slot one peer may")
        } else {
            None
        };
        if let Some(reason) = full {
            if std::mem::replace(&mut held.warned, true) {
                debug!(peer = %peer.fmt_short(), reason, "refusing a session");
            } else {
                warn!(
                    peer = %peer.fmt_short(),
                    reason,
                    total = self.total,
                    per_peer = self.per_peer,
                    "refusing a session at the session caps; later refusals log at debug",
                );
            }
            drop(held);
            let code = SessionError::TooManyRequests;
            connection.close(code.to_code().into(), code.to_string().as_bytes());
            return Err(Rejection::new(reason).with_code(code));
        }
        let id = held.next;
        held.next += 1;
        held.slots.insert(id, (peer, connection.weak_handle()));
        Ok(SessionSlot {
            id,
            held: self.held.clone(),
        })
    }
}

/// A session's place under the caps of [`SessionSlots`], free again once it drops.
#[derive(Debug)]
#[must_use = "dropping the slot frees it"]
pub struct SessionSlot {
    id: u64,
    held: Arc<Mutex<HeldSlots>>,
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        // Frees the slot even if a panic elsewhere poisoned the lock.
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.slots.remove(&self.id);
    }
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
    use crate::test_util::endpoint;

    /// Opens a connection from `from` to `to`, and returns the accepted end and the dialed one.
    async fn connection(from: &iroh::Endpoint, to: &iroh::Endpoint) -> (Connection, Connection) {
        let (dialed, accepted) = tokio::join!(from.connect(to.addr(), crate::ALPN), async {
            to.accept().await.expect("an open endpoint").await
        });
        (accepted.expect("accepted"), dialed.expect("dialed"))
    }

    /// A closing session keeps its slot in the total, but no longer counts for its peer.
    #[tokio::test]
    async fn a_closing_session_holds_its_slot_but_not_its_peers_share() {
        let (alice, bob, carol) = (endpoint().await, endpoint().await, endpoint().await);
        bob.set_alpns(vec![crate::ALPN.to_vec()]);
        let slots = SessionSlots::new(2, 1);
        let (old, _dialed) = connection(&alice, &bob).await;
        let held = slots.take(&old).expect("a free slot");
        let (second, _dialed) = connection(&alice, &bob).await;
        slots.take(&second).expect_err("past the peer's share");

        old.close(0u32.into(), b"bye");
        let (reconnect, _dialed) = connection(&alice, &bob).await;
        let _reconnected = slots.take(&reconnect).expect("the peer's share is free");
        let (other, _dialed) = connection(&carol, &bob).await;
        slots
            .take(&other)
            .expect_err("the closing session holds its slot");
        drop(held);
        let (other, _dialed) = connection(&carol, &bob).await;
        let _slot = slots.take(&other).expect("the dropped slot is free");
    }

    #[test]
    fn connect_options_debug_hides_the_token() {
        let options = ConnectOpts::default().with_token("secret.jwt".parse().expect("a token"));
        let debug = format!("{options:?}");
        assert!(!debug.contains("secret"), "{debug}");
    }
}
