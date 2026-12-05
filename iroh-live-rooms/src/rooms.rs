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
use iroh_live_node::{Node, peer_group::PeerGroupOptions};
use iroh_smol_kv::ExpiryConfig;
use n0_error::{e, stack_error};
use n0_future::{join_all, task::AbortOnDropHandle};
use n0_watcher::Watchable;
use tokio::sync::{OnceCell, mpsc, oneshot};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    actor::{Actor, EXPIRY_CHECK_INTERVAL, STATE_HORIZON},
    room::{Inner, Joined, Room, RoomState, WeakRoom},
    ticket::RoomTicket,
};

/// The ALPN rooms speak, iroh-gossip's.
///
/// [`Rooms::mount`] mounts the service under it.
pub const ALPN: &[u8] = iroh_gossip::ALPN;

/// An error from a room or the room service.
#[stack_error(derive, add_meta, from_sources)]
#[non_exhaustive]
pub enum Error {
    /// The room's gossip topic could not be joined.
    #[error(transparent)]
    Gossip(iroh_gossip::Error),
    /// The node failed a publication, a subscription or a dial.
    #[error(transparent)]
    Node(iroh_live_node::Error),
    /// The room was left.
    #[error("the room was left")]
    Left,
    /// The ticket names an owner, and rooms with an owner are not supported yet.
    #[error("rooms with an owner are not supported yet")]
    OwnerModeUnsupported,
}

/// How to join a room.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct JoinOptions {
    /// The name this member announces, if any.
    pub display_name: Option<String>,
    /// Whether members behind one egress pull each remote broadcast once.
    pub forwarding: bool,
}

impl JoinOptions {
    /// Returns these options with `name` as the name this member announces.
    #[must_use]
    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// Lets members behind one egress pull each remote broadcast once. Off by default.
    ///
    /// With forwarding on, the members of a site, behind one NAT or public
    /// address, agree on one member that pulls each remote broadcast across
    /// the site's uplink and serves it to the others. [`Room::subscribe`]
    /// then reads through the node's route table, so that member may serve
    /// it. A member that forwards can pass on a forged broadcast of another
    /// member, so turn it on only among members that trust each other.
    /// Members may differ in this setting: a member with forwarding off reads
    /// every member directly, and every member reads it directly.
    #[must_use]
    pub fn with_forwarding(mut self, forwarding: bool) -> Self {
        self.forwarding = forwarding;
        self
    }
}

/// Rooms on one endpoint.
///
/// Owns the gossip instance all rooms on the endpoint share, and the tasks
/// behind the rooms joined here. Cheap to clone, and
/// [`shutdown`](Self::shutdown) ends it for every clone. Dropping the last
/// clone stops every room joined here at once, including a leave still in
/// progress, so call [`leave_all`](Self::leave_all) first.
///
/// # Examples
///
/// ```no_run
/// # async fn run(node: iroh_live_node::Node, ticket: iroh_live_rooms::RoomTicket)
/// # -> Result<(), iroh_live_rooms::Error> {
/// use iroh_live_rooms::Rooms;
///
/// let rooms = Rooms::new(&node);
/// // Mount the service with `rooms.mount(router_builder)` to accept members.
/// let room = rooms.join(&ticket, Some("ada".into())).await?;
/// # drop(room);
/// rooms.shutdown().await;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Rooms {
    node: Node,
    gossip: Gossip,
    /// Set once the gossip has shut down, so the router's shutdown does not repeat it.
    shut_down: Arc<OnceCell<()>>,
    /// Set when [`shutdown`](Self::shutdown) starts.
    ///
    /// The rooms joined here read it, so the gossip map ending under them is
    /// a clean stop and not a failure.
    closing: Arc<AtomicBool>,
    /// Set once the service is mounted on a router.
    mounted: Arc<AtomicBool>,
    /// Set once a join has warned that the service is not mounted.
    warned_unmounted: Arc<AtomicBool>,
    /// The rooms joined here, for [`leave_all`](Self::leave_all).
    ///
    /// Owns every room's actor task: dropping the last clone aborts those
    /// still running, and an entry goes once its actor has stopped.
    joined: Arc<Mutex<Vec<JoinedRoom>>>,
}

/// A room joined on a [`Rooms`], with the task running its actor.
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
}

impl Rooms {
    /// Creates the room service on `node`'s endpoint, with its own gossip.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn new(node: &Node) -> Self {
        let gossip = Gossip::builder().spawn(node.endpoint().clone());
        Self::with_gossip(node, gossip)
    }

    /// Creates the room service over an existing gossip instance.
    ///
    /// The service takes over the gossip: [`shutdown`](Self::shutdown) shuts
    /// it down.
    #[must_use]
    pub fn with_gossip(node: &Node, gossip: Gossip) -> Self {
        Self {
            node: node.clone(),
            gossip,
            shut_down: Arc::default(),
            closing: Arc::default(),
            mounted: Arc::default(),
            warned_unmounted: Arc::default(),
            joined: Arc::default(),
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
    ///
    /// Tells the other members at once, as [`Room::leave`] does for one room.
    /// The rooms are left concurrently. A room whose last handle dropped is
    /// leaving already, and this waits until it is done. Call it before
    /// [`shutdown`](Self::shutdown), which would cut those leaves short. Not
    /// cancellation safe: call it again to finish.
    pub async fn leave_all(&self) {
        let rooms: Vec<Arc<Inner>> = {
            let mut joined = self.joined.lock().expect("poisoned");
            joined.retain(|room| !room.actor.is_finished());
            joined.iter().filter_map(JoinedRoom::running).collect()
        };
        join_all(rooms.iter().map(|room| room.leave())).await;
    }

    /// Shuts the gossip down for every clone.
    ///
    /// Leaves every gossip topic, so the rooms joined here stop. Call
    /// [`leave_all`](Self::leave_all) first to tell the other members at
    /// once. Idempotent, and concurrent calls wait for the same shutdown.
    pub async fn shutdown(&self) {
        self.closing.store(true, Ordering::Relaxed);
        self.shut_down
            .get_or_init(|| async {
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
    /// member. If the last handle of this room dropped and the room is still
    /// leaving, the join waits for the leave first, within seconds.
    /// [`join_with`](Self::join_with) takes more options.
    ///
    /// # Errors
    ///
    /// As [`join_with`](Self::join_with).
    pub async fn join(
        &self,
        ticket: &RoomTicket,
        display_name: Option<String>,
    ) -> Result<Room, Error> {
        let options = JoinOptions {
            display_name,
            ..JoinOptions::default()
        };
        self.join_with(ticket, options).await
    }

    /// Joins the room `ticket` names, with `options`.
    ///
    /// Creates the room's peer group at `rooms/<room id>`, subscribes to the
    /// room's gossip topic and starts announcing this member.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::OwnerModeUnsupported`] for a ticket with an owner,
    /// with [`Error::Node`] if the peer group cannot be created, such as when
    /// this node joined the room already with other options, and with
    /// [`Error::Gossip`] if the gossip topic cannot be joined.
    pub async fn join_with(
        &self,
        ticket: &RoomTicket,
        options: JoinOptions,
    ) -> Result<Room, Error> {
        if ticket.owner().is_some() {
            return Err(e!(Error::OwnerModeUnsupported));
        }
        if !self.mounted.load(Ordering::Relaxed)
            && !self.warned_unmounted.swap(true, Ordering::Relaxed)
        {
            warn!("rooms are not mounted on a router: peers cannot reach this member's gossip");
        }
        let topic = ticket.topic_id();
        // The leave writes this member's announcement too. Written after the
        // new one, it would show this member as gone until the next refresh.
        let leaving: Vec<Arc<Inner>> = {
            let joined = self.joined.lock().expect("poisoned");
            joined
                .iter()
                .filter(|room| room.room.is_dropped())
                .filter_map(JoinedRoom::running)
                .filter(|inner| inner.ticket.topic_id() == topic)
                .collect()
        };
        if !leaving.is_empty() {
            debug!(topic = %topic.fmt_short(), "waiting for the dropped room to leave");
            join_all(leaving.iter().map(|room| room.leave())).await;
        }
        let room_id = ticket.room_id();
        let me = self.node.endpoint().id();
        // The room carries the hints over gossip, so the peer group publishes
        // no hint track and dials no session only to read one.
        let peer_group = self.node.peer_group(
            room_id.root(),
            PeerGroupOptions::default()
                .with_forwarding(options.forwarding)
                .with_app_hints(),
        )?;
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
            forwarding: options.forwarding,
            leave,
            display_name: Watchable::new(options.display_name),
            done: Watchable::new(false),
            #[cfg(feature = "test-util")]
            restart_map,
        });
        let actor = Actor {
            inner: inner.clone(),
            kv,
            writer,
            members: BTreeMap::new(),
            hints: BTreeMap::new(),
            sessions: BTreeSet::new(),
            resync: None,
            rooms_closing: self.closing.clone(),
        };
        let span = info_span!("room", room = %room_id, me = %me.fmt_short());
        // Not aborted with the last handle, but with the last `Rooms` clone:
        // the actor leaves and stops by itself, within seconds.
        let (joined, dropped) = oneshot::channel();
        let actor = AbortOnDropHandle::new(tokio::spawn(
            actor.run(inbox, dropped, restarts).instrument(span),
        ));
        info!(room = %room_id, forwarding = options.forwarding, "joined room");
        let room = Room {
            inner,
            _joined: Arc::new(Joined { _dropped: joined }),
        };
        let mut joined = self.joined.lock().expect("poisoned");
        joined.retain(|room| !room.actor.is_finished());
        joined.push(JoinedRoom {
            room: room.downgrade(),
            actor,
        });
        Ok(room)
    }
}

/// The gossip handler of a [`Rooms`], which shuts the rooms down with the router.
#[derive(Debug, Clone)]
struct Handler(Rooms);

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

    /// Mounting the service marks it mounted, which stops the unmounted warning.
    #[tokio::test]
    async fn mounting_marks_the_rooms_mounted() {
        let endpoint = Endpoint::bind(iroh_live_node::MinimalPreset)
            .await
            .expect("binds");
        let node = Node::new(endpoint.clone(), NodeConfig::default());
        let rooms = Rooms::new(&node);
        assert!(!rooms.mounted.load(Ordering::Relaxed));

        let router = rooms.mount(Router::builder(endpoint)).spawn();
        assert!(rooms.mounted.load(Ordering::Relaxed));
        router.shutdown().await.expect("the router shuts down");
    }

    /// Dropping the last `Rooms` clone aborts a leave still in progress.
    ///
    /// The room's last handle and the service drop together, before the
    /// actor runs its leave, so only the abort can stop it. Waiting on the
    /// room's state then returns at once rather than hanging.
    #[tokio::test]
    async fn dropping_the_rooms_aborts_a_pending_leave() {
        let endpoint = Endpoint::bind(iroh_live_node::MinimalPreset)
            .await
            .expect("binds");
        let node = Node::new(endpoint, NodeConfig::default());
        let rooms = Rooms::new(&node);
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
