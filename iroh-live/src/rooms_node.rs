//! A node with rooms, set up in one call.

use iroh::{Endpoint, protocol::Router};
use iroh_live_node::{EndpointConfig, EndpointError, Node, NodeConfig, PeerAreas};
use iroh_live_rooms::RoomService;
use tracing::warn;

/// A node that serves both live broadcasts and rooms, with its router.
///
/// The node uses the default [`NodeConfig`] and declares the rooms peer area,
/// [`RoomService::peer_area`], beside `live/{peer}`: room members publish
/// into it at their spots under the room's root, and other peers only what
/// this node reads from them, such as a caller's side while a
/// [call service](crate::calls) runs.
/// The router accepts the node's sessions and the rooms' gossip, so other
/// members can reach this one.
///
/// # Examples
///
/// ```no_run
/// use iroh_live::{EndpointConfig, RoomsNode, rooms::RoomTicket};
///
/// # async fn run() -> Result<(), iroh_live::Error> {
/// let live = RoomsNode::bind(EndpointConfig::from_env()?).await?;
/// let room = live
///     .rooms
///     .join(&RoomTicket::generate(), Some("ada".into()))
///     .await?;
/// println!("room ticket: {}", room.ticket());
/// // At exit.
/// live.shutdown().await;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RoomsNode {
    /// The node, which declares `live/{peer}` and `rooms/{group}/{peer}`.
    pub node: Node,
    /// The room service on the node's endpoint.
    pub rooms: RoomService,
    /// The router that accepts the node's sessions and the rooms' gossip.
    pub router: Router,
}

impl RoomsNode {
    /// Binds an endpoint with `config` and serves live broadcasts and rooms on it.
    ///
    /// # Errors
    ///
    /// Fails if the endpoint cannot be bound.
    pub async fn bind(config: EndpointConfig) -> Result<Self, EndpointError> {
        Ok(Self::new(config.bind().await?))
    }

    /// Serves live broadcasts and rooms on an endpoint bound already.
    ///
    /// Takes over the endpoint: [`shutdown`](Self::shutdown) closes it.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn new(endpoint: Endpoint) -> Self {
        let areas = PeerAreas::default()
            .with_area(RoomService::peer_area())
            .expect("rooms lies apart from live");
        let config = NodeConfig::default()
            .with_peer_areas(areas)
            .expect("the declarations keep live");
        let node = Node::new(endpoint.clone(), config);
        let rooms = RoomService::new(&node).expect("the node declares the rooms area");
        let router = rooms.mount(node.mount(Router::builder(endpoint))).spawn();
        Self {
            node,
            rooms,
            router,
        }
    }

    /// Leaves every joined room, then shuts the node and the router down.
    ///
    /// Leaving tells the other members at once, see [`RoomService::shutdown`].
    /// A room whose last handle dropped is leaving already, and the shutdown
    /// waits for it. The router's shutdown stops the node and the
    /// rooms, then closes the endpoint. Each step is bounded: leaving takes
    /// seconds at most even with every other member gone, and closing the
    /// endpoint waits for each peer to acknowledge the close, for up to a
    /// few seconds for a peer that vanished.
    ///
    /// Not cancellation safe. A shutdown cut short, such as by a timeout
    /// around it, can leave the endpoint dropped without being closed, so
    /// let it finish.
    pub async fn shutdown(&self) {
        if let Err(err) = self.router.shutdown().await {
            warn!(error = %err, "the router failed to shut down");
        }
    }
}
