//! The MoQ handshake of a direct session, dialed or accepted.

use std::sync::Arc;

use iroh::{EndpointAddr, EndpointId, endpoint::Connection};
use moq_net::{NodeId, SessionError, auth, origin};
use n0_error::e;
use tracing::info;

use crate::{
    ConnectOpts, Direction, Error, Grant, SessionRequest,
    admission::{SessionSlot, authorize},
    node::Shared,
    state::{Authorized, served},
    transport,
};

/// Returns the moq node id that tags the routes of every session with the peer `id`.
///
/// The node hands it to `with_peer_node`, and moq reports it back as
/// [`RouteInfo::peer_node`](origin::RouteInfo::peer_node) on every route the
/// session announced. It is derived from the id, so every session with one
/// peer has the same node id. The first eight bytes of an ed25519 key are
/// already uniform. The value is masked below 2^53, since JavaScript clients
/// read node ids as numbers.
pub(crate) fn node_id(id: &EndpointId) -> NodeId {
    let bytes: [u8; 8] = id.as_bytes()[..8]
        .try_into()
        .expect("an endpoint id is 32 bytes");
    let value = u64::from_le_bytes(bytes) & ((1u64 << 53) - 1);
    NodeId::new(value.max(1)).expect("at least one")
}

/// Authorizes `auth` for what a direct session with `peer` may see now, under `grant`.
///
/// Called before the session starts, so its first announcements already keep
/// to the grant. The node re-authorizes it as its publications change.
/// `media_relay_role` is set for a session that the peer dialed in the media
/// relay role, which sees only `Granted` publications.
pub(crate) fn authorize_direct(
    shared: &Shared,
    auth: &auth::Handle,
    peer: EndpointId,
    media_relay_role: bool,
    grant: &Grant,
) {
    let authorized = Authorized::new(grant.clone());
    let view = shared.state.lock().expect("poisoned").direct_link_grant(
        &peer,
        media_relay_role,
        Some(&authorized),
    );
    auth.authorize(&view);
}

/// Returns where a session writes what its peer announces.
///
/// That is the route table, tagged [`origin::Link::Peer`] and scoped to
/// everything: the session's grant is the only gate, so a grant that
/// widens later, as a claim does, takes effect on the live session.
pub(crate) fn subscriber(shared: &Shared) -> origin::Producer {
    shared.table.clone().with_link(origin::Link::Peer)
}

/// Everything a session needs to run, produced by a dial or an admission.
pub(crate) struct SessionParts {
    pub(crate) peer: EndpointId,
    /// Whether the peer dialed the session in the media relay role.
    pub(crate) media_relay_role: bool,
    pub(crate) connection: Connection,
    pub(crate) direction: Direction,
    /// What the policy decided for the session before the handshake.
    pub(crate) grant: Grant,
    /// The count of `Node::reauthorize` calls before that decision started.
    pub(crate) reauthorized: u64,
    pub(crate) request: SessionRequest,
    pub(crate) moq: moq_net::Session,
    pub(crate) driver: moq_net::Driver,
    /// The session's grant, which the node keeps up to date.
    pub(crate) auth: auth::Handle,
    /// The accepted session's slot, held until the session ends.
    pub(crate) slot: Option<SessionSlot>,
}

/// Dials `peer` and completes the MoQ handshake as the client.
///
/// Asks the node's policy first. The session's grant is in place
/// before the handshake, so the dialed peer sees only what its grant and the
/// audiences let it see, as an accepted one does.
pub(crate) async fn dial_session(
    shared: Arc<Shared>,
    peer: EndpointAddr,
    options: ConnectOpts,
) -> Result<SessionParts, Error> {
    let peer_id = peer.id;
    let request = SessionRequest::new("");
    let (grant, reauthorized) = authorize(&shared, peer_id, &request, Direction::Dialed)
        .await
        .map_err(|source| {
            info!(reason = source.reason(), code = %source.code(), "the policy rejected the dial");
            e!(Error::Rejected { source })
        })?;
    let transport =
        transport::Transport::connect_with_opts(&shared.endpoint, peer, options.quic.clone())
            .await?;
    let connection = transport.connection().clone();
    let auth = auth::Handle::new();
    authorize_direct(&shared, &auth, peer_id, false, &grant);
    let (moq, driver) = client_handshake(&shared, transport, &options, peer_id, auth.clone())
        .await
        .map_err(|source| match source {
            moq_net::Error::Session(SessionError::Unauthorized | SessionError::App(_)) => {
                e!(Error::Refused { source })
            }
            source => e!(Error::Moq { source }),
        })?;
    Ok(SessionParts {
        peer: peer_id,
        media_relay_role: false,
        connection,
        direction: Direction::Dialed,
        grant,
        reauthorized,
        request,
        moq,
        driver,
        auth,
        slot: None,
    })
}

/// Returns the default bounds on what one peer session may make a node hold.
///
/// [`NodeConfig::with_session_limits`](crate::NodeConfig::with_session_limits)
/// replaces them. moq holds a slot for every path a peer announces, inside
/// its grant or not, and an iroh identity costs nothing, so a peer session
/// gets far tighter bounds than moq's defaults, which suit a relay mesh. A
/// peer publishes a handful of broadcasts, so 1,024 announcements leave two
/// orders of magnitude of room.
/// 256 KiB of path bytes allows 256 bytes a path at the full count, and
/// 4,096 tracks a dozen tracks for each of a few hundred broadcasts. A peer
/// past the announcement bounds loses the session. moq keeps the newest
/// group of every track it reads, past any cache bound, so 64 MiB bound them
/// together: a group of a few seconds of high-bitrate video takes a few MiB.
/// Past the bound the session first drops the frames every reader has read,
/// so a reader that joins mid-group starts at the next group, and only then
/// whole groups, the lowest priority first. A node in the media relay role
/// passes its groups on to peers that join at any time, so it keeps 256 MiB,
/// the bound moq-relay puts on a client that publishes into it. Media relay
/// links keep moq's defaults, since they carry many publishers.
///
/// The bounds hold per session, for every peer whatever its grant, so a
/// trusted peer with a wide grant hits them too.
/// [`NodeConfig::with_max_sessions`](crate::NodeConfig::with_max_sessions)
/// caps how many sessions peers may open. moq applies the byte bound only on
/// moq-lite-07, the one version the iroh transport speaks; a transport on
/// another version would keep the count bound alone.
pub(crate) fn peer_limits(media_relay_role: bool) -> moq_net::session::Limits {
    let mut limits = moq_net::session::Limits::default();
    limits.announces = 1_024;
    limits.announce_bytes = 256 << 10;
    limits.tracks = 4_096;
    limits.live_edges = Some(if media_relay_role {
        256 << 20
    } else {
        64 << 20
    });
    limits
}

/// Completes the MoQ handshake as the client, over a transport this node dialed.
///
/// Offers the node's served table to the peer within what `auth` authorizes,
/// and writes what the peer announces to the route table. In the node's
/// media relay role the SETUP path carries
/// [`MEDIA_RELAY_ROLE`](moq_ext_access::MEDIA_RELAY_ROLE), so the peer offers
/// only what a media relay may pass on. Fails with
/// [`moq_net::Error::Timeout`] after [`transport::HANDSHAKE_TIMEOUT`], as the
/// accepting side does.
pub(crate) async fn client_handshake(
    shared: &Shared,
    transport: transport::Transport,
    options: &ConnectOpts,
    peer: EndpointId,
    auth: auth::Handle,
) -> Result<(moq_net::Session, moq_net::Driver), moq_net::Error> {
    let mut client = moq_net::Client::new()
        .with_publisher(served(&shared.table, origin::Link::Peer))
        .with_subscriber(subscriber(shared))
        .with_peer_node(node_id(&peer))
        .with_limits(shared.session_limits)
        .with_auth(auth);
    if let Some(cost) = options.cost {
        client = client.with_cost(cost);
    }
    if let Some(token) = options
        .token
        .as_ref()
        .map(|token| moq_ext_access::token::setup_token(token.as_str()))
    {
        client = client.with_token(token);
    }
    if shared.media_relay_role {
        let mut url = url::Url::parse("moqt://iroh/").expect("a valid URL");
        url.query_pairs_mut().append_pair(
            moq_ext_access::ROLE_QUERY_KEY,
            moq_ext_access::MEDIA_RELAY_ROLE,
        );
        client = client.with_url(url);
    }
    // The handshake waits for the peer's SETUP and its answer to the connection
    // credential. A peer that never sends it would hold the dial, and every
    // connect queued behind it, until the connection closes.
    tokio::time::timeout(
        transport::HANDSHAKE_TIMEOUT,
        client.connect(moq_net::clock::Instant::now(), transport),
    )
    .await
    .map_err(|_| moq_net::Error::Timeout)?
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    #[test]
    fn the_node_id_is_stable_and_in_range() {
        let id = SecretKey::generate().public();
        let node = node_id(&id);
        assert_eq!(node, node_id(&id), "the same id gives the same node id");
        assert!(node.get() < 1 << 53, "{node}");
        assert_ne!(
            node,
            node_id(&SecretKey::generate().public()),
            "two ids give two node ids"
        );
    }
}
