//! The room service: joins rooms over one gossip instance.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use iroh::{
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, RouterBuilder},
};
use iroh_gossip::Gossip;
use iroh_live_node::{
    Node, PeerArea, PeerGroup,
    site::{PeerGroupOptions, SiteRule},
};
use iroh_smol_kv::ExpiryConfig;
use n0_error::{e, stack_error};
use n0_future::{join_all, task::AbortOnDropHandle};
use n0_watcher::{Watchable, Watcher};
use tokio::sync::{OnceCell, mpsc, oneshot};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    actor::{Actor, EXPIRY_CHECK_INTERVAL, STATE_HORIZON},
    room::{Inner, Joined, Room, RoomState, WeakRoom},
    ticket::{RoomId, RoomTicket},
};

/// The ALPN rooms speak, iroh-gossip's.
///
/// [`RoomService::mount`] mounts the service under it.
pub const ALPN: &[u8] = iroh_gossip::ALPN;

/// An error from a room or the room service.
#[stack_error(derive, add_meta, from_sources)]
#[non_exhaustive]
pub enum Error {
    /// The room's gossip topic could not be joined.
    #[error(transparent)]
    Gossip(iroh_gossip::Error),
    /// The node failed to publish, subscribe or dial.
    #[error(transparent)]
    Node(iroh_live_node::Error),
    /// The room was left.
    #[error("the room was left")]
    Left,
    /// The node does not declare the rooms peer area, [`RoomService::peer_area`].
    #[error(
        "the node does not declare the rooms peer area rooms/{{group}}/{{peer}}; \
         declare RoomService::peer_area() in its peer areas"
    )]
    NoRoomsPeerArea,
}

/// How [`RoomService::join_with`] joins a room.
///
/// # Examples
///
/// ```no_run
/// # async fn example(rooms: iroh_live_rooms::RoomService, ticket: iroh_live_rooms::RoomTicket)
/// # -> Result<(), iroh_live_rooms::Error> {
/// use iroh_live_rooms::JoinOptions;
///
/// let room = rooms
///     .join_with(
///         &ticket,
///         None,
///         JoinOptions::default().with_site_forwarding(true),
///     )
///     .await?;
/// # drop(room);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default)]
pub struct JoinOptions {
    peer_group: PeerGroupOptions,
}

impl JoinOptions {
    /// Turns site forwarding on or off for the room. Off by default.
    ///
    /// The room carries the members' hints over its gossip. See
    /// [`PeerGroupOptions::with_site_forwarding`] for what it trusts the
    /// members at the site with.
    #[must_use]
    pub fn with_site_forwarding(mut self, site_forwarding: bool) -> Self {
        self.peer_group = self.peer_group.with_site_forwarding(site_forwarding);
        self
    }

    /// Decides who shares this node's site with `rule` instead of the direct-LAN default.
    ///
    /// See [`SiteRule`] for what a rule must uphold, and call
    /// [`Room::recheck_sites`] when the data the rule reads changes.
    #[must_use]
    pub fn with_site_rule(mut self, rule: impl SiteRule) -> Self {
        self.peer_group = self.peer_group.with_site_rule(rule);
        self
    }

    /// Lets this member serve remote members' broadcasts to its site, as [`PeerGroupOptions::with_ingress`] does.
    #[must_use]
    pub fn with_ingress(mut self, ingress: bool) -> Self {
        self.peer_group = self.peer_group.with_ingress(ingress);
        self
    }

    /// Lets the members at other sites read this member through their site's ingress, as [`PeerGroupOptions::with_forwarded`] does.
    ///
    /// The choice holds until the room is left: a
    /// [`join_with`](RoomService::join_with) of a room that is still joined
    /// keeps its options.
    #[must_use]
    pub fn with_forwarded(mut self, forwarded: bool) -> Self {
        self.peer_group = self.peer_group.with_forwarded(forwarded);
        self
    }
}

/// Rooms on one endpoint.
///
/// Owns the gossip instance all rooms on the endpoint share, and the tasks
/// behind the rooms joined here. Cheap to clone, and
/// [`shutdown`](Self::shutdown) leaves every room and ends it for every
/// clone. Dropping the last clone stops every room joined here at once,
/// including a leave still in progress, so shut it down first.
///
/// # Examples
///
/// ```no_run
/// # async fn run(node: iroh_live_node::Node, ticket: iroh_live_rooms::RoomTicket)
/// # -> Result<(), iroh_live_rooms::Error> {
/// use iroh_live_rooms::RoomService;
///
/// let rooms = RoomService::new(&node)?;
/// // Mount the service with `rooms.mount(router_builder)` to accept members.
/// let room = rooms.join(&ticket, Some("ada".into())).await?;
/// # drop(room);
/// rooms.shutdown().await;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct RoomService {
    node: Node,
    gossip: Gossip,
    /// Set once the gossip has shut down, so the router's shutdown does not repeat it.
    shut_down: Arc<OnceCell<()>>,
    /// Set when [`shutdown`](Self::shutdown) has left the rooms and stops the gossip.
    ///
    /// The rooms joined here read it, so the gossip map ending under them is
    /// a clean stop and not a failure.
    closing: Arc<AtomicBool>,
    /// Set once the service is mounted on a router.
    mounted: Arc<AtomicBool>,
    /// Set once a join has warned that the service is not mounted.
    warned_unmounted: Arc<AtomicBool>,
    /// Held across a join, so two joins of one room cannot both start it.
    joining: Arc<tokio::sync::Mutex<()>>,
    /// The rooms joined here, which [`shutdown`](Self::shutdown) leaves.
    ///
    /// Owns every room's actor task: dropping the last clone aborts those
    /// still running, and an entry goes once its actor has stopped.
    joined: Arc<Mutex<Vec<JoinedRoom>>>,
    /// The peer group of each room joined here, kept after a leave.
    ///
    /// The node allows one peer group per root, so a join reuses the peer
    /// group that a handle or a broadcast of an earlier join still holds.
    /// Lock it after `joined` when both are held.
    peer_groups: Arc<Mutex<BTreeMap<RoomId, PeerGroup>>>,
}

/// A room joined on a [`RoomService`], with the task running its actor.
#[derive(Debug)]
struct JoinedRoom {
    room: WeakRoom,
    /// Runs on after the room's last handle drops, until the leave is done.
    actor: AbortOnDropHandle<()>,
}

impl JoinedRoom {
    /// Returns the room's shared state while its actor runs.
    fn running(&self) -> Option<Arc<Inner>> {
        if self.actor.is_finished() {
            None
        } else {
            self.room.inner()
        }
    }

    /// Returns whether the actor has stopped and no handle keeps the room's peer group.
    fn is_gone(&self) -> bool {
        self.actor.is_finished() && self.room.inner().is_none()
    }
}

impl RoomService {
    /// Returns the peer area of rooms, `rooms/{group}/{peer}`, which a node must declare to run rooms.
    ///
    /// Each room is a group in it, so a member publishes only at its spot
    /// `rooms/<room id>/<member id>`. `iroh_live::RoomsNode` declares it, and
    /// another node declares it with [`NodeConfig::with_peer_area`].
    ///
    /// [`NodeConfig::with_peer_area`]: iroh_live_node::NodeConfig::with_peer_area
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::NodeConfig;
    /// use iroh_live_rooms::RoomService;
    ///
    /// let config = NodeConfig::default().with_peer_area(RoomService::peer_area())?;
    /// # drop(config);
    /// # Ok::<_, iroh_live_node::Error>(())
    /// ```
    #[must_use]
    pub fn peer_area() -> PeerArea {
        PeerArea::per_group(crate::ticket::rooms_prefix())
    }

    /// Creates the room service on `node`'s endpoint, with its own gossip.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NoRoomsPeerArea`] when `node` does not declare
    /// [`peer_area`](Self::peer_area).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn new(node: &Node) -> Result<Self, Error> {
        Self::check_peer_area(node)?;
        let gossip = Gossip::builder().spawn(node.endpoint().clone());
        Self::with_gossip(node, gossip)
    }

    /// Creates the room service over an existing gossip instance.
    ///
    /// The service takes over the gossip: [`shutdown`](Self::shutdown) shuts
    /// it down.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NoRoomsPeerArea`] when `node` does not declare
    /// [`peer_area`](Self::peer_area).
    pub fn with_gossip(node: &Node, gossip: Gossip) -> Result<Self, Error> {
        Self::check_peer_area(node)?;
        Ok(Self {
            node: node.clone(),
            gossip,
            shut_down: Arc::default(),
            closing: Arc::default(),
            mounted: Arc::default(),
            warned_unmounted: Arc::default(),
            joining: Arc::default(),
            joined: Arc::default(),
            peer_groups: Arc::default(),
        })
    }

    /// Fails unless `node` declares the rooms peer area.
    fn check_peer_area(node: &Node) -> Result<(), Error> {
        if node.peer_areas().declares(&Self::peer_area()) {
            Ok(())
        } else {
            Err(e!(Error::NoRoomsPeerArea))
        }
    }

    /// Mounts the service's gossip protocol on `router` under [`ALPN`].
    ///
    /// Without it, other members cannot reach this one's gossip. The router's
    /// shutdown calls [`shutdown`](Self::shutdown).
    #[must_use]
    pub fn mount(&self, router: RouterBuilder) -> RouterBuilder {
        self.mounted.store(true, Ordering::Relaxed);
        router.accept(ALPN, Handler(self.clone()))
    }

    /// Leaves every room joined here, and waits for the leaves in progress.
    async fn leave_all(&self) {
        let rooms: Vec<Arc<Inner>> = {
            let mut joined = self.joined.lock().expect("poisoned");
            joined.retain(|room| !room.is_gone());
            joined.iter().filter_map(JoinedRoom::running).collect()
        };
        join_all(rooms.iter().map(|room| room.leave())).await;
    }

    /// Leaves every room joined here, then shuts the gossip down for every clone.
    ///
    /// Leaving tells the other members at once, as [`Room::leave`] does for
    /// one room. The rooms are left concurrently, and a room whose last
    /// handle dropped is leaving already, so the shutdown waits until it is
    /// done. Each leave takes seconds at most, even with every other member
    /// gone. The router's shutdown calls this when the service is
    /// [mounted](Self::mount). Idempotent, and concurrent calls wait for the
    /// same shutdown. Not cancellation safe: call it again to finish.
    pub async fn shutdown(&self) {
        self.shut_down
            .get_or_init(|| async {
                self.leave_all().await;
                self.closing.store(true, Ordering::Relaxed);
                if let Err(err) = self.gossip.shutdown().await {
                    warn!(error = %err, "failed to shut down the rooms' gossip");
                }
                debug!("rooms shut down");
            })
            .await;
    }

    /// Joins the room `ticket` names, as `display_name` if given.
    ///
    /// Subscribes to the room's gossip topic and starts announcing this
    /// member. If this node is in the room already, returns that room, with
    /// `display_name` as its name. If the room is still leaving, the join
    /// waits for the leave, which takes seconds at most. A publication from
    /// an earlier join of the same room that is still alive reaches the
    /// members of the new join and the media relays trusted under the room's
    /// root. Unpublish or drop it to keep it out of the new join.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Node`] if the node cannot create the room's peer
    /// group: another peer group already holds `rooms/<room id>`, or the node
    /// has shut down. Fails with [`Error::Gossip`]
    /// if the gossip topic cannot be joined.
    pub async fn join(
        &self,
        ticket: &RoomTicket,
        display_name: Option<String>,
    ) -> Result<Room, Error> {
        self.join_with(ticket, display_name, JoinOptions::default())
            .await
    }

    /// Joins the room `ticket` names, as [`join`](Self::join) does, with `options`.
    ///
    /// A room whose peer group lives on from an earlier join keeps the options
    /// it was created with.
    ///
    /// # Errors
    ///
    /// As [`join`](Self::join), and `MediaRelayRoleSiteForwarding` in
    /// [`Error::Node`] for site forwarding on a node in the media relay role.
    pub async fn join_with(
        &self,
        ticket: &RoomTicket,
        display_name: Option<String>,
        options: JoinOptions,
    ) -> Result<Room, Error> {
        if !self.mounted.load(Ordering::Relaxed)
            && !self.warned_unmounted.swap(true, Ordering::Relaxed)
        {
            warn!("rooms are not mounted on a router: peers cannot reach this member's gossip");
        }
        let _joining = self.joining.lock().await;
        let topic = ticket.topic_id();
        let room_id = ticket.room_id();
        // A leave writes this member's announcement too. Written after the
        // new one, it would show this member as gone until the next refresh.
        let mut leaving = Vec::new();
        for entry in self.joined.lock().expect("poisoned").iter() {
            let Some(inner) = entry
                .running()
                .filter(|inner| inner.ticket.topic_id() == topic)
            else {
                continue;
            };
            match entry.room.upgrade() {
                Some(room) if !inner.is_leaving() => {
                    debug!(room = %room_id, "the room is joined already");
                    room.set_display_name(display_name);
                    return Ok(room);
                }
                _ => leaving.push(inner),
            }
        }
        if !leaving.is_empty() {
            debug!(room = %room_id, "waiting for the room to leave");
            join_all(leaving.iter().map(|room| room.leave())).await;
        }
        let me = self.node.endpoint().id();
        drop(leaving);
        let peer_group = self.peer_group(room_id, options.peer_group)?;
        let gossip_topic = self
            .gossip
            .subscribe(topic, ticket.bootstrap().to_vec())
            .await?;
        let kv = iroh_smol_kv::Client::local(
            gossip_topic,
            iroh_smol_kv::Config {
                anti_entropy_interval: Duration::from_secs(60),
                fast_anti_entropy_interval: Duration::from_secs(1),
                expiry: Some(ExpiryConfig {
                    check_interval: EXPIRY_CHECK_INTERVAL,
                    horizon: STATE_HORIZON,
                }),
            },
        );
        let writer = kv.write(self.node.endpoint().secret_key().clone());

        let (leave, inbox) = mpsc::channel(1);
        // Without `test-util` nothing keeps the sender, so the actor's
        // restart branch never fires.
        let (restart_map, restarts) = mpsc::channel(1);
        #[cfg(not(feature = "test-util"))]
        drop(restart_map);
        let inner = Arc::new(Inner {
            me,
            ticket: ticket.clone(),
            node: self.node.clone(),
            state: Watchable::new(RoomState::default()),
            peer_group,
            leave,
            display_name: Watchable::new(display_name),
            done: Watchable::new(false),
            #[cfg(feature = "test-util")]
            restart_map,
        });
        let actor = Actor {
            inner: inner.clone(),
            kv,
            writer,
            members: BTreeMap::new(),
            sessions: BTreeSet::new(),
            hints: BTreeMap::new(),
            resync: None,
            rooms_closing: self.closing.clone(),
        };
        let span = info_span!("room", room = %room_id, me = %me.fmt_short());
        // Not aborted with the last handle, but with the last `RoomService` clone:
        // the actor leaves and stops by itself, within seconds.
        let (joined, dropped) = oneshot::channel();
        let actor = AbortOnDropHandle::new(tokio::spawn(
            actor.run(inbox, dropped, restarts).instrument(span),
        ));
        info!(room = %room_id, "joined room");
        let room = Room {
            inner,
            _joined: Arc::new(Joined { _dropped: joined }),
        };
        let mut joined = self.joined.lock().expect("poisoned");
        joined.retain(|room| !room.is_gone());
        joined.push(JoinedRoom {
            room: room.downgrade(),
            actor,
        });
        Ok(room)
    }
}

impl RoomService {
    /// Returns the peer group of room `id`, the one an earlier join left or a new one with `options`.
    ///
    /// Forgets the peer groups that no room handle and no publication uses
    /// any more.
    fn peer_group(&self, id: RoomId, options: PeerGroupOptions) -> Result<PeerGroup, Error> {
        let published = self.node.published_paths().get();
        // Lock order: `joined`, then `peer_groups`, then the node state. The
        // `retain` below takes the node state when it drops the last handle
        // of a peer group. Nothing that holds the node state takes the first
        // two locks.
        let joined = self.joined.lock().expect("poisoned");
        let mut peer_groups = self.peer_groups.lock().expect("poisoned");
        peer_groups.retain(|kept, peer_group| {
            joined.iter().any(|entry| {
                entry
                    .room
                    .inner()
                    .is_some_and(|inner| inner.ticket.room_id() == *kept)
            }) || published
                .iter()
                .any(|path| path.has_prefix(peer_group.root()))
        });
        if let Some(peer_group) = peer_groups.get(&id) {
            return Ok(peer_group.clone());
        }
        let peer_group = self.node.peer_group_with(id.root(), options)?;
        peer_groups.insert(id, peer_group.clone());
        Ok(peer_group)
    }
}

/// The gossip handler of a [`RoomService`], which shuts the rooms down with the router.
#[derive(Debug, Clone)]
struct Handler(RoomService);

impl ProtocolHandler for Handler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.0.gossip.accept(connection).await
    }

    async fn shutdown(&self) {
        self.0.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use iroh::{Endpoint, protocol::Router};
    use iroh_live_node::NodeConfig;

    use super::*;

    /// Returns a node on `endpoint` that declares the rooms peer area.
    fn rooms_node(endpoint: Endpoint) -> Node {
        let config = NodeConfig::default()
            .with_peer_area(RoomService::peer_area())
            .expect("apart from live");
        Node::new(endpoint, config)
    }

    /// The service refuses a node without the rooms peer area at once, before any join.
    #[tokio::test]
    async fn a_node_without_the_rooms_area_has_no_room_service() {
        let endpoint = Endpoint::bind(iroh_live_node::MinimalPreset)
            .await
            .expect("binds");
        let node = Node::new(endpoint.clone(), NodeConfig::default());
        let err = RoomService::new(&node).expect_err("no rooms area");
        assert!(matches!(err, Error::NoRoomsPeerArea { .. }), "{err}");
        RoomService::new(&rooms_node(endpoint)).expect("the rooms area");
    }

    /// Mounting the service marks it mounted, which stops the unmounted warning.
    #[tokio::test]
    async fn mounting_marks_the_rooms_mounted() {
        let endpoint = Endpoint::bind(iroh_live_node::MinimalPreset)
            .await
            .expect("binds");
        let node = rooms_node(endpoint.clone());
        let rooms = RoomService::new(&node).expect("the rooms area");
        assert!(!rooms.mounted.load(Ordering::Relaxed));

        let router = rooms.mount(Router::builder(endpoint)).spawn();
        assert!(rooms.mounted.load(Ordering::Relaxed));
        router.shutdown().await.expect("the router shuts down");
    }

    /// Dropping the last `RoomService` clone aborts a leave still in progress.
    ///
    /// The room's last handle and the service drop together, before the
    /// actor runs its leave, so only the abort can stop it. Waiting on the
    /// room's state then returns at once rather than hanging.
    #[tokio::test]
    async fn dropping_the_rooms_aborts_a_pending_leave() {
        let endpoint = Endpoint::bind(iroh_live_node::MinimalPreset)
            .await
            .expect("binds");
        let node = rooms_node(endpoint);
        let rooms = RoomService::new(&node).expect("the rooms area");
        let room = rooms
            .join(&RoomTicket::generate(), None)
            .await
            .expect("joins");
        let inner = room.inner.clone();
        drop(room);
        drop(rooms);
        tokio::time::timeout(iroh_live_node::test_util::TIMEOUT, inner.leave())
            .await
            .expect("the aborted actor stopped");
        assert!(inner.done.get());
    }
}
