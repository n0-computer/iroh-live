//! The MoQ handshake of a direct session, dialed or accepted.

use std::sync::Arc;

use iroh::{EndpointAddr, EndpointId, endpoint::Connection};
use moq_ext_access::Viewer;
use moq_net::{NodeId, SessionError, auth, origin};
use n0_error::e;
use tracing::{info, warn};

use crate::{
    ConnectOptions, Direction, Error, Grant, SessionRequest, admission::authorize, node::Shared,
    policy::Authorization, state::served, transport,
};

/// Returns the moq node id a link's session with the node `id` is pinned to, which attributes its routes to the link.
///
/// The node hands it to `with_peer_node`, and moq reports it back as
/// [`RouteInfo::peer_node`](origin::RouteInfo::peer_node) on every route the
/// session announced. Derived from the id, so every session with one peer
/// carries the same node id. The first eight bytes of an ed25519 key are
/// already uniform. Masked below 2^53, since JavaScript clients read node
/// ids as numbers.
pub(crate) fn node_id(id: &EndpointId) -> NodeId {
    let bytes: [u8; 8] = id.as_bytes()[..8]
        .try_into()
        .expect("an endpoint id is 32 bytes");
    let value = u64::from_le_bytes(bytes) & ((1u64 << 53) - 1);
    NodeId::new(value.max(1)).expect("at least one")
}

/// Authorizes `auth` for what a direct session with `peer` may see now.
///
/// Called before the session starts, so its first announcements already keep
/// to the grant. The node re-authorizes it as its publications change.
pub(crate) fn authorize_direct(
    shared: &Shared,
    auth: &auth::Handle,
    peer: EndpointId,
    grant: &Grant,
) {
    let view = shared
        .state
        .lock()
        .expect("poisoned")
        .link_view(Viewer::Direct(&peer), grant);
    auth.authorize(&view);
}

/// Returns where a session writes what its peer announces.
///
/// That is the route table, tagged [`origin::Link::Peer`] and scoped to
/// everything: the session's authorization is the only gate, so a grant that
/// widens later, as a ticket claim does, takes effect on the live session.
pub(crate) fn subscriber(shared: &Shared) -> origin::Producer {
    shared.table.clone().with_link(origin::Link::Peer)
}

/// Everything a session needs to run, produced by a dial or an admission.
pub(crate) struct SessionParts {
    pub(crate) peer: EndpointId,
    pub(crate) connection: Connection,
    pub(crate) direction: Direction,
    /// What the policy decided for the session before the handshake.
    pub(crate) authorization: Authorization,
    /// The count of `Node::reauthorize` calls before that decision started.
    pub(crate) reauthorized: u64,
    pub(crate) request: SessionRequest,
    /// The token this node presented, on a session it dialed.
    pub(crate) presented: Option<String>,
    /// The origin the peer's announcements enter, on a session a ticket opened.
    ///
    /// `None` for a session that announces into the route table.
    pub(crate) ticket_origin: Option<origin::Consumer>,
    pub(crate) moq: moq_net::Session,
    pub(crate) driver: moq_net::Driver,
    /// The session's authorization, which the node keeps up to date.
    pub(crate) auth: auth::Handle,
}

/// Dials `peer` and completes the MoQ handshake as the client.
///
/// Asks the node's policy first. The session's authorization is in place
/// before the handshake, so the dialed peer sees only what its grant and the
/// audiences let it see, as an accepted one does. The peer's announcements
/// enter `ticket`, an origin of one ticket subscription's own, if given, and
/// the route table otherwise. A ticket's session offers the peer nothing.
pub(crate) async fn dial_session(
    shared: Arc<Shared>,
    peer: EndpointAddr,
    options: ConnectOptions,
    ticket: Option<origin::Producer>,
) -> Result<SessionParts, Error> {
    let peer_id = peer.id;
    let request = SessionRequest::new(options.path.as_deref().unwrap_or_default());
    let (authorization, reauthorized) = authorize(&shared, peer_id, &request, Direction::Dialed)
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
    // A ticket's session is receive-only: it offers the publisher none of
    // this node's publications, from the handshake on.
    let mut grant = authorization.grant.clone();
    if ticket.is_some() {
        grant.subscribe = Default::default();
    }
    authorize_direct(&shared, &auth, peer_id, &grant);
    let served = served(&shared.table);
    let (moq, driver) = client_handshake(
        transport,
        &options,
        peer_id,
        ticket.is_none().then_some(&served),
        Some(ticket.clone().unwrap_or_else(|| subscriber(&shared))),
        auth.clone(),
    )
    .await
    .map_err(|source| match source {
        moq_net::Error::Session(SessionError::Unauthorized | SessionError::App(_)) => {
            e!(Error::Refused { source })
        }
        source => e!(Error::Moq { source }),
    })?;
    Ok(SessionParts {
        peer: peer_id,
        connection,
        direction: Direction::Dialed,
        authorization,
        reauthorized,
        request,
        presented: options.token.map(|token| token.as_str().to_owned()),
        ticket_origin: ticket.map(|ticket| ticket.consume()),
        moq,
        driver,
        auth,
    })
}

/// Completes the MoQ handshake as the client, over a transport this node dialed.
///
/// Offers `publish` to the peer within what `auth` authorizes and, if given,
/// writes what the peer announces to `subscriber`. Fails with
/// [`moq_net::Error::Timeout`] after [`transport::HANDSHAKE_TIMEOUT`], as the
/// accepting side does.
pub(crate) async fn client_handshake(
    transport: transport::Transport,
    options: &ConnectOptions,
    peer: EndpointId,
    publish: Option<&origin::Consumer>,
    subscriber: Option<origin::Producer>,
    auth: auth::Handle,
) -> Result<(moq_net::Session, moq_net::Driver), moq_net::Error> {
    let mut client = moq_net::Client::new()
        .with_peer_node(node_id(&peer))
        .with_auth(auth);
    if let Some(publish) = publish {
        client = client.with_publisher(publish.clone());
    }
    if let Some(subscriber) = subscriber {
        client = client.with_subscriber(subscriber);
    }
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
    // The SETUP of moq-lite-06, the newest version a node dials with, has no
    // token field, so the token also rides the setup path.
    if options.path.is_some() || options.token.is_some() {
        let target = moq_ext_access::token::setup_url(
            options.path.as_deref().unwrap_or_default(),
            options.token.as_ref().map(auth::Token::as_str),
        );
        match url::Url::parse(&format!("moqt://iroh{target}")) {
            Ok(url) => client = client.with_url(url),
            Err(err) => {
                // Logged without the query, which holds the token.
                let path = target
                    .split_once('?')
                    .map_or(target.as_str(), |(path, _)| path);
                warn!(error = %err, %path, "setup target is no valid URL, requesting the root")
            }
        }
    }
    // moq-lite-06 starts without a round trip, but moq-lite-07 waits for the
    // peer's SETUP and its answer to the connection credential. A peer that never sends it
    // would hold the dial, and every connect queued behind it, until the
    // connection closes.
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
