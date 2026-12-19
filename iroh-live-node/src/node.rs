//! The node: one route table, its publications, and its links.

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, RouterBuilder},
};
use moq_net::{NodeId, Path, Prefix, origin};
use n0_error::{AnyError, e};
use n0_future::{Stream, StreamExt, stream, task::AbortOnDropHandle};
use n0_watcher::{Watchable, Watcher};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, info, info_span, trace, warn};

use crate::{
    BroadcastTicket, ConnectOpts, Direction, Error, Grant, LinkId, MediaRelayConfig,
    MediaRelayLink, PeerArea, PeerAreas, PublishBuilder, Session, SessionSlots, SubscribeBuilder,
    actor::{Actor, ActorMessage},
    admission,
    handshake::{self, SessionParts},
    peer_group::PeerGroup,
    policy::{self, DynPolicy, Policy},
    reauth, relay, route,
    state::State,
};

/// The default time a node waits for its policy to decide about a session.
pub const DECIDE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many messages may wait for the node's actor.
///
/// Every message is a connect or a session to register. Sixteen absorb a
/// burst of dials, and a full inbox only makes the next sender wait.
const ACTOR_INBOX: usize = 16;

/// The default of [`NodeConfig::with_max_sessions`].
const MAX_SESSIONS: usize = 256;

/// The default of [`NodeConfig::with_max_sessions_per_peer`].
const MAX_SESSIONS_PER_PEER: usize = 8;

/// The configuration of a [`Node`].
#[derive(Clone, derive_more::Debug)]
#[non_exhaustive]
pub struct NodeConfig {
    /// Decides which peers may hold a session with the node, set by [`with_policy`](Self::with_policy).
    policy: Option<Arc<dyn DynPolicy<EndpointId>>>,
    /// How long the node waits for each decision of its policy, set by [`with_decide_timeout`](Self::with_decide_timeout).
    decide_timeout: Duration,
    /// A route table to use instead of a new one, set by [`with_route_table`](Self::with_route_table).
    #[debug("{}", table.is_some())]
    table: Option<origin::Producer>,
    /// The peer area declarations, set by [`with_peer_areas`](Self::with_peer_areas).
    pub(crate) peer_areas: PeerAreas,
    /// The prefix of the home area, set by [`with_home_area`](Self::with_home_area).
    home_area: Prefix,
    /// Whether every session this node dials is in the media relay role, set by [`with_media_relay_role`](Self::with_media_relay_role).
    media_relay_role: bool,
    /// How many sessions the node accepts at once, set by [`with_max_sessions`](Self::with_max_sessions).
    max_sessions: usize,
    /// How many sessions the node accepts at once from one peer, set by [`with_max_sessions_per_peer`](Self::with_max_sessions_per_peer).
    max_sessions_per_peer: usize,
    /// What each peer session may make the node hold, set by [`with_session_limits`](Self::with_session_limits).
    session_limits: Option<moq_net::session::Limits>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            policy: None,
            decide_timeout: DECIDE_TIMEOUT,
            table: None,
            peer_areas: PeerAreas::default(),
            home_area: PeerArea::default().prefix().clone(),
            media_relay_role: false,
            max_sessions: MAX_SESSIONS,
            max_sessions_per_peer: MAX_SESSIONS_PER_PEER,
            session_limits: None,
        }
    }
}

impl NodeConfig {
    /// Returns this configuration with `policy` deciding which peers may connect, and their grants.
    ///
    /// The node cuts what a grant lets a peer publish to its
    /// [peer areas](Self::with_peer_areas): a prefix at an area's root, such
    /// as `live`, keeps the peer's spot there, `live/<its id>`, and a prefix
    /// outside every peer area stays whole. So
    /// `Grant::publish_under("live".parse::<Prefix>()?)` lets every peer
    /// publish at its spot in `live`, and a grant that also lets peers publish
    /// elsewhere names those prefixes. A grant that publishes above a peer
    /// area, such as [`Grant::everything`], is a rejection, as if the policy
    /// had rejected the session. Beyond the grant, a peer publishes the paths
    /// this node reads from it, as [`Node::subscribe`] describes, and a peer
    /// group member its spot in the group's area. Whatever the grant, each
    /// peer session keeps to the [session limits](Self::with_session_limits).
    ///
    /// [`Prefix`]: moq_net::Prefix
    ///
    /// The node asks it when it accepts a session, after the peer's MoQ
    /// SETUP, and before it dials a peer. A rejection closes an accepted
    /// session with the rejection's code, and fails a dial with
    /// [`Error::Rejected`]. Each session is decided on its own, with the
    /// request and token it opened with, so a peer's second session asks
    /// the policy again.
    ///
    /// The node asks again about a live session when its grant
    /// expires and on [`Node::reauthorize`], with
    /// [`Event::Reauthorize`](policy::Event::Reauthorize). An expired
    /// session may do nothing until the new decision applies.
    ///
    /// Without one, the policy is [`policy::Open`] with
    /// [`Grant::subscribe_only`]: every peer may subscribe to anything, and
    /// publishes only what this node reads from it.
    #[must_use]
    pub fn with_policy(mut self, policy: impl Policy<EndpointId>) -> Self {
        self.policy = Some(Arc::new(policy));
        self
    }

    /// Returns this configuration with `timeout` bounding each decision of the policy.
    ///
    /// A decision that takes longer is a rejection with
    /// [`moq_net::SessionError::Timeout`]. The default is [`DECIDE_TIMEOUT`]. Raise it
    /// when a person answers, as with a [`policy::Queue`].
    ///
    /// When the node asks again about a live session, a timeout or a full
    /// queue ([`moq_net::SessionError::TooManyRequests`]) is no rejection: the
    /// session keeps its grant, and the node asks again later.
    #[must_use]
    pub fn with_decide_timeout(mut self, timeout: Duration) -> Self {
        self.decide_timeout = timeout;
        self
    }

    /// Returns this configuration with `table` as the node's route table, instead of a new one.
    ///
    /// Use it for a table that outlives the node, such as a media relay's
    /// cluster origin. What peers announce into the node, which their grants
    /// and this node's reads allow, enters the table and passes on to
    /// whatever else reads it. The caller runs its driver. The node serves its links
    /// only the table's local view, which hides the routes of handles tagged
    /// [`Link::Peer`](origin::Link::Peer) or
    /// [`Link::Upstream`](origin::Link::Upstream).
    #[must_use]
    pub fn with_route_table(mut self, table: origin::Producer) -> Self {
        self.table = Some(table);
        self
    }

    /// Returns this configuration with `areas` as the node's peer area declarations, `live/{peer}` by default.
    ///
    /// Inside a peer area a peer publishes only at its spot, whatever the
    /// policy grants, and a grant that publishes above one is refused (see
    /// [`PeerAreas`]). A read of a path in a spot takes the spot's peer as its
    /// publisher. A [peer group](Node::peer_group) lives only on a group's
    /// peer area, which a declaration per group such as
    /// `rooms/{group}/{peer}` provides.
    ///
    /// The declarations must include the home area, see
    /// [`with_home_area`](Self::with_home_area). Neither call adds anything
    /// behind the other's back, so set the home first.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::{NodeConfig, PeerArea, PeerAreas};
    ///
    /// // live/{peer}, a per-member studio area, and a prefix no peer publishes in.
    /// let areas = PeerAreas::default()
    ///     .with_area("studio/a/{peer}".parse()?)?
    ///     .with_reserved("admin".parse()?)?;
    /// let config = NodeConfig::default().with_peer_areas(areas)?;
    /// // A node whose only peer area is fleet/{peer}: the home first.
    /// let fleet = NodeConfig::default()
    ///     .with_home_area("fleet".parse()?)?
    ///     .with_peer_areas(PeerAreas::new().with_area(PeerArea::new("fleet".parse()?))?)?;
    /// # drop((config, fleet));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidPeerArea`] when `areas` does not declare the
    /// home area; set another home first with
    /// [`with_home_area`](Self::with_home_area).
    pub fn with_peer_areas(mut self, areas: PeerAreas) -> Result<Self, Error> {
        let home = PeerArea::new(self.home_area.clone());
        if !areas.declares(&home) {
            return Err(e!(Error::InvalidPeerArea {
                area: home.to_string(),
                reason: "the declarations leave out the home area; set another home first",
            }));
        }
        self.peer_areas = areas;
        Ok(self)
    }

    /// Returns this configuration with `area` declared beside the current declarations.
    ///
    /// # Errors
    ///
    /// Fails as [`PeerAreas::with_area`] does.
    pub fn with_peer_area(mut self, area: PeerArea) -> Result<Self, Error> {
        self.peer_areas = self.peer_areas.with_area(area)?;
        Ok(self)
    }

    /// Returns this configuration with `<prefix>/{peer}` as the home area, `live` by default, and declares it.
    ///
    /// [`Node::publish`] puts `name` at `<prefix>/<this node>/<name>`, and
    /// [`Node::path_for`] a peer's at `<prefix>/<peer>/<name>`. The area is
    /// declared beside the current declarations, which keep `live/{peer}`, so
    /// `live/<x>/...` keeps naming its peer on a mixed network. Declaring an
    /// area that is declared already changes nothing.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::NodeConfig;
    ///
    /// // Publishes at fleet/<this node>/<name>, and declares live/{peer} and fleet/{peer}.
    /// let config = NodeConfig::default().with_home_area("fleet".parse()?)?;
    /// # drop(config);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::PeerAreaOverlap`] when the area overlaps another
    /// declaration, and with [`Error::InvalidPeerArea`] for the empty prefix
    /// or one too deep for an id and a name.
    pub fn with_home_area(mut self, prefix: Prefix) -> Result<Self, Error> {
        self.peer_areas = self.peer_areas.with_area(PeerArea::new(prefix.clone()))?;
        self.home_area = prefix;
        Ok(self)
    }

    /// Returns this configuration for a node in the media relay role.
    ///
    /// A media relay passes what it reads on to other peers. Every session
    /// such a node dials says so in its SETUP path (see
    /// [`MEDIA_RELAY_ROLE`](moq_ext_access::MEDIA_RELAY_ROLE)), and the peer
    /// then offers on that session only its
    /// [`Audience::Granted`](crate::Audience::Granted) publications, never one
    /// meant for chosen peers or a peer group.
    ///
    /// Only the sessions this node dials are marked, since a peer that dials
    /// in would be offered everything its audiences allow. So such a node
    /// refuses every session it accepts, with
    /// [`SessionError::Unauthorized`](moq_net::SessionError::Unauthorized). A media relay that
    /// pulls the broadcast a ticket names dials the publisher from a node in
    /// this role.
    #[must_use]
    pub fn with_media_relay_role(mut self) -> Self {
        self.media_relay_role = true;
        self
    }

    /// Returns this configuration with at most `max` sessions accepted at once, 256 by default.
    ///
    /// An iroh identity costs nothing, so one party can open sessions from
    /// many keys, and only this cap bounds how many. It bounds the count, not
    /// memory: each session may hold up to its
    /// [session limits](Self::with_session_limits), and its connection up to
    /// 16 MiB of data QUIC received but the node has not read yet, under
    /// [`MoqPreset`](crate::MoqPreset). A session counts once the policy
    /// admits it, and one past the cap is refused with
    /// [`SessionError::TooManyRequests`](moq_net::SessionError::TooManyRequests).
    /// Until then it waits in one of 64 places of its own, which make room by
    /// closing the oldest connection that has not sent its SETUP, see
    /// [`SessionSlots::pending`]: peers the policy refuses, or that stall
    /// their handshake, never keep an admitted peer out. A policy that takes a
    /// while to decide narrows this, since peers that keep 64 decisions
    /// running close the oldest of them. With a policy that admits everyone,
    /// enough idle sessions fill the cap and keep new peers out until they
    /// leave. A cap of zero refuses every session.
    ///
    /// Sessions this node dials do not count: an application that reads from
    /// every peer a room lists dials however many peers the room's members
    /// name.
    #[must_use]
    pub fn with_max_sessions(mut self, max: usize) -> Self {
        self.max_sessions = max;
        self
    }

    /// Returns this configuration with at most `max` sessions accepted at once from one peer, 8 by default.
    ///
    /// It keeps one peer from taking every session the node accepts, and a
    /// session past it is refused as one past
    /// [`with_max_sessions`](Self::with_max_sessions) is. It bounds the
    /// peer's waiting connections too, closing its oldest. A peer holds one
    /// accepted session, and more only while an old connection lingers after
    /// the peer restarted. A session whose connection is closing no longer
    /// counts, so a peer that reconnects at once is admitted. A cap of zero
    /// refuses every session.
    #[must_use]
    pub fn with_max_sessions_per_peer(mut self, max: usize) -> Self {
        self.max_sessions_per_peer = max;
        self
    }

    /// Returns this configuration with `limits` bounding what each peer session may make the node hold.
    ///
    /// They apply to every direct session, dialed or accepted, whatever its
    /// grant. The defaults allow 1,024 announcements with 256 KiB of path
    /// bytes, 4,096 tracks, and 64 MiB in the newest groups of the tracks the
    /// node reads, or 256 MiB in the
    /// [media relay role](Self::with_media_relay_role), far below moq's,
    /// which suit a relay mesh. Raise them for a peer that announces many
    /// broadcasts into this node, such as an aggregator. A peer past the
    /// announcement bounds loses the session. Media relay links keep moq's
    /// defaults.
    #[must_use]
    pub fn with_session_limits(mut self, limits: moq_net::session::Limits) -> Self {
        self.session_limits = Some(limits);
        self
    }
}

/// A MoQ node on an iroh endpoint.
///
/// A node publishes broadcasts, reads the broadcasts of peers and media
/// relays, and decides which peer sees what. The [crate docs](crate)
/// introduce these concepts. Mount the node on a
/// [`Router`](iroh::protocol::Router) with [`mount`](Self::mount) so that
/// peers can connect to it. A node is cheap to clone, and
/// [`shutdown`](Self::shutdown) ends it for every clone.
///
/// # Examples
///
/// Publish a broadcast and serve it to whoever connects:
///
/// ```no_run
/// use iroh::{Endpoint, protocol::Router};
/// use iroh_live_node::{MinimalPreset, Node, NodeConfig, Publication};
///
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let endpoint = Endpoint::bind(MinimalPreset).await?;
/// let node = Node::new(endpoint.clone(), NodeConfig::default());
/// let _router = node.mount(Router::builder(endpoint)).spawn();
///
/// // Published at live/<this node's id>/camera while `publication` lives.
/// let publication: Publication = node.publish("camera").build()?;
/// // Writes a track into the broadcast.
/// let _track = publication
///     .broadcast()
///     .create_track("video", None)
///     .ok_or("the track exists")?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, derive_more::Debug)]
#[debug("Node({}, origin node {})", shared.id.fmt_short(), shared.table.node())]
pub struct Node {
    pub(crate) shared: Arc<Shared>,
    /// Aborts the node's tasks when the last handle drops.
    pub(crate) tasks: Arc<Tasks>,
}

/// What every handle of a node shares.
pub(crate) struct Shared {
    pub(crate) endpoint: Endpoint,
    pub(crate) id: EndpointId,
    pub(crate) policy: Arc<dyn DynPolicy<EndpointId>>,
    pub(crate) decide_timeout: Duration,
    /// Whether the node dials every session in the media relay role, see [`NodeConfig::with_media_relay_role`].
    pub(crate) media_relay_role: bool,
    /// The slots of accepted sessions, see [`NodeConfig::with_max_sessions`].
    pub(crate) slots: SessionSlots,
    /// What each peer session may make the node hold, see [`NodeConfig::with_session_limits`].
    pub(crate) session_limits: moq_net::session::Limits,
    /// The peers whose sessions the application asked to re-decide, until the actor takes them.
    pub(crate) reauth_requests: Mutex<reauth::Requests>,
    /// Wakes the actor for new [`reauth_requests`](Self::reauth_requests).
    pub(crate) reauth_notify: Notify,
    /// The node's peer area declarations, which cut every grant and decide which paths a read may claim.
    pub(crate) areas: PeerAreas,
    /// The home area, which places this node's named broadcasts.
    pub(crate) home: PeerArea,
    pub(crate) table: origin::Producer,
    /// The node's publications and links.
    ///
    /// Lock order: this lock first, then a subscription's `routes`. Never
    /// await while holding either.
    pub(crate) state: Mutex<State>,
    pub(crate) sessions: Watchable<Vec<Session>>,
    pub(crate) actor: mpsc::Sender<ActorMessage>,
    pub(crate) shutdown: CancellationToken,
    pub(crate) done: Watchable<bool>,
    /// Set by [`Node::mount`], or by the first session the node accepts.
    mounted: AtomicBool,
    /// Set once a publish has warned that no peer can connect.
    warned_unreachable: AtomicBool,
    /// Set once a node in the media relay role has warned that it refused an accepted session.
    pub(crate) warned_refused_accept: AtomicBool,
    /// Set once the policy's grant above a peer area has warned.
    pub(crate) warned_grant_above_area: AtomicBool,
}

/// The node's tasks, kept apart from [`Shared`] so the tasks can hold it.
pub(crate) struct Tasks {
    /// Cancelled on drop, so [`Node::closed`] resolves when the last handle goes.
    shutdown: CancellationToken,
    _actor: AbortOnDropHandle<()>,
    /// Runs the route table's driver, unless the caller supplied the table.
    _table: Option<AbortOnDropHandle<()>>,
    /// Relay links, by link id.
    pub(crate) relays: Mutex<HashMap<LinkId, crate::relay::RelayTask>>,
}

impl Drop for Tasks {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl Node {
    /// Creates a node on `endpoint`.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn new(endpoint: Endpoint, config: NodeConfig) -> Self {
        let id = endpoint.id();
        let (table, table_task) = match config.table {
            Some(table) => (table, None),
            None => {
                // A fresh node id per run: moq-lite-07 takes a stable node id
                // across restarts for one node and would merge their routes.
                let (table, task) = route::spawn_table(origin::Config::default());
                (table, Some(task))
            }
        };
        let policy: Arc<dyn DynPolicy<EndpointId>> = config
            .policy
            .unwrap_or_else(|| Arc::new(policy::Open(Grant::subscribe_only())));
        let (actor_tx, actor_rx) = mpsc::channel(ACTOR_INBOX);
        let shared = Arc::new(Shared {
            endpoint,
            id,
            policy,
            decide_timeout: config.decide_timeout,
            media_relay_role: config.media_relay_role,
            slots: SessionSlots::new(config.max_sessions, config.max_sessions_per_peer),
            session_limits: config
                .session_limits
                .unwrap_or_else(|| handshake::peer_limits(config.media_relay_role)),
            reauth_requests: Mutex::new(reauth::Requests::default()),
            reauth_notify: Notify::new(),
            areas: config.peer_areas.clone(),
            home: PeerArea::new(config.home_area),
            table,
            state: Mutex::new(State::new(config.peer_areas)),
            sessions: Watchable::new(Vec::new()),
            actor: actor_tx,
            shutdown: CancellationToken::new(),
            done: Watchable::new(false),
            mounted: AtomicBool::new(false),
            warned_unreachable: AtomicBool::new(false),
            warned_refused_accept: AtomicBool::new(false),
            warned_grant_above_area: AtomicBool::new(false),
        });
        info!(id = %id.fmt_short(), node = %shared.table.node(), "moq node started");
        let shutdown = shared.shutdown.clone();
        let actor = Actor::new(shared.clone());
        let actor_task = tokio::spawn(
            actor
                .run(actor_rx)
                .instrument(info_span!("moq", id = %id.fmt_short())),
        );
        Self {
            shared,
            tasks: Arc::new(Tasks {
                shutdown,
                _actor: AbortOnDropHandle::new(actor_task),
                _table: table_task,
                relays: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Returns `router` with the node registered for [`ALPN`](crate::ALPN), so peers can connect.
    ///
    /// Without a router, or an accept loop of your own that hands connections
    /// to the node, the endpoint refuses every incoming connection. A node in
    /// the [media relay role](NodeConfig::with_media_relay_role) refuses
    /// every session it accepts, so it has no use for a router.
    #[must_use]
    pub fn mount(&self, router: RouterBuilder) -> RouterBuilder {
        debug_assert_eq!(
            router.endpoint().id(),
            self.shared.id,
            "the router runs on another endpoint"
        );
        if self.shared.media_relay_role {
            warn!(
                "a node in the media relay role is mounted, but it refuses every session it accepts"
            );
        }
        self.shared.mounted.store(true, Ordering::Relaxed);
        router.accept(crate::ALPN, self.clone())
    }

    /// Returns the endpoint id of the node.
    #[must_use]
    pub fn id(&self) -> EndpointId {
        self.shared.id
    }

    /// Reports whether the node is in the [media relay role](NodeConfig::with_media_relay_role).
    #[must_use]
    pub fn is_media_relay_role(&self) -> bool {
        self.shared.media_relay_role
    }

    /// Returns the grant the policy decided for the newest session with `peer` that holds one.
    ///
    /// This is the policy's own decision, before the node adds the paths it
    /// reads from the peer and cuts it to the peer's spots. Outside tests, use
    /// [`Session::grant`], which includes both and grants nothing once the
    /// grant expires.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn decided_grant(&self, peer: EndpointId) -> Option<Grant> {
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .newest_grant(&peer)
            .cloned()
    }

    /// Asks the policy again about every live session with `peer`.
    ///
    /// Call it when state the policy reads changes, such as a
    /// [`filter`](Policy::filter) predicate. The decisions run in the
    /// background: a new grant replaces a session's, and a
    /// rejection closes that session with its code.
    ///
    /// A session with any peer whose first decision is still running at the
    /// call holds nothing until the policy decides about it again, so no
    /// session keeps rights from before the call.
    pub fn reauthorize(&self, peer: EndpointId) {
        self.shared.state.lock().expect("poisoned").reauthorized += 1;
        self.shared
            .reauth_requests
            .lock()
            .expect("poisoned")
            .peers
            .insert(peer);
        self.shared.reauth_notify.notify_one();
    }

    /// Asks the policy again about every live session.
    ///
    /// The same as [`reauthorize`](Self::reauthorize) for every peer.
    pub fn reauthorize_all(&self) {
        self.shared.state.lock().expect("poisoned").reauthorized += 1;
        self.shared.reauth_requests.lock().expect("poisoned").all = true;
        self.shared.reauth_notify.notify_one();
    }

    /// Returns a future that resolves when the node shuts down.
    ///
    /// Resolves once [`shutdown`](Self::shutdown) starts, or once the last
    /// handle drops. Cancellation safe.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static {
        self.shared.shutdown.clone().cancelled_owned()
    }

    /// Returns the endpoint the node runs on.
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.shared.endpoint
    }

    /// Returns a builder that publishes this node's broadcast `name`.
    ///
    /// The node's [home area](NodeConfig::with_home_area) places the name,
    /// at `live/<this node's id>/<name>` by default. By default every session
    /// whose grant lets it read the path sees the broadcast, and the builder
    /// can set another [`Audience`](crate::Audience).
    ///
    /// A grant lists path prefixes, and a prefix covers every path beneath
    /// it. So a publication beneath another, with a narrower audience, hides
    /// the upper one from every link outside that audience: a peer that may
    /// not see `live/<id>/cam/private` cannot see `live/<id>/cam` either.
    /// Publish a private broadcast beside a public one, not beneath it. moq
    /// limits the size of a grant, which bounds how many publications one
    /// peer can see (see [`moq_ext_access::visible_paths`]).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(node: iroh_live_node::Node) -> Result<(), Box<dyn std::error::Error>> {
    /// use iroh_live_node::Publication;
    ///
    /// // Published at live/<this node's id>/studio while `studio` lives.
    /// let studio: Publication = node.publish("studio").build()?;
    /// let _track = studio
    ///     .broadcast()
    ///     .create_track("video", None)
    ///     .ok_or("the track exists")?;
    /// println!("{}", studio.ticket());
    /// # Ok(())
    /// # }
    /// ```
    pub fn publish(&self, name: &str) -> PublishBuilder<'_> {
        PublishBuilder::named(self, name)
    }

    /// Returns a builder that publishes at exactly `path`.
    ///
    /// Use it for a path outside the home area, such as a shared space that a
    /// token grants. It may place a broadcast anywhere, in another peer's spot
    /// too, since peer areas bind what peers publish into this node, not what
    /// the node publishes itself. Otherwise it works as
    /// [`publish`](Self::publish).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(node: iroh_live_node::Node) -> Result<(), Box<dyn std::error::Error>> {
    /// use iroh_live_node::Publication;
    ///
    /// let cam: Publication = node.publish_at("spaces/alice/bob/cam").build()?;
    /// # drop(cam);
    /// # Ok(())
    /// # }
    /// ```
    pub fn publish_at(
        &self,
        path: impl TryInto<Path, Error: Into<moq_net::Error>>,
    ) -> PublishBuilder<'_> {
        PublishBuilder::at(self, crate::error::to_path(path))
    }

    /// Returns a ticket for `peer`'s broadcast `name`, at its path in this node's home area.
    ///
    /// Does not check that anything is published there.
    ///
    /// # Errors
    ///
    /// Fails as [`path_for`](Self::path_for) does.
    pub fn ticket_for(&self, peer: EndpointId, name: &str) -> Result<BroadcastTicket, Error> {
        let path = self.path_for(peer, name)?;
        Ok(BroadcastTicket::at(peer, path))
    }

    /// Returns the path of `peer`'s broadcast `name` in this node's home area, `<home>/<peer>/<name>`.
    ///
    /// Does not check that anything is published there.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] for a name that is empty or holds a
    /// `/`, and with [`Error::InvalidPath`] if it makes no valid path.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run(node: iroh_live_node::Node, peer: iroh::EndpointId)
    /// # -> Result<(), iroh_live_node::Error> {
    /// let camera = node.subscribe(node.path_for(peer, "camera")?).await?;
    /// # drop(camera);
    /// # Ok(())
    /// # }
    /// ```
    pub fn path_for(&self, peer: EndpointId, name: &str) -> Result<Path, Error> {
        self.shared.home.path_for(peer, name)
    }

    /// Returns the node's peer area declarations.
    ///
    /// See [`NodeConfig::with_peer_areas`].
    #[must_use]
    pub fn peer_areas(&self) -> &PeerAreas {
        &self.shared.areas
    }

    /// Returns the paths this node publishes, as they change.
    #[must_use]
    pub fn published_paths(&self) -> n0_watcher::Direct<BTreeSet<Path>> {
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .published
            .watch()
    }

    /// Warns once if no peer can connect to the node to read `path`.
    ///
    /// Forgetting to mount the node fails silently otherwise: dialers get an
    /// ALPN error, and the publisher logs nothing.
    pub(crate) fn warn_if_unreachable(&self, path: &Path) {
        if self.shared.mounted.load(Ordering::Relaxed)
            || !self.tasks.relays.lock().expect("poisoned").is_empty()
            || self.shared.warned_unreachable.swap(true, Ordering::Relaxed)
        {
            return;
        }
        warn!(
            %path,
            "publishing on a node that is neither mounted on a router nor attached to a relay: \
             only peers this node dials can read it"
        );
    }

    /// Returns a builder that subscribes to the broadcast at `path` when awaited.
    ///
    /// By default the publisher is the peer whose spot holds the path, such as
    /// Bob for `live/<bob>/cam`, and the read takes any carrier allowed for
    /// it. [`SubscribeBuilder::from`] names the publisher of a path outside
    /// every peer area, and [`SubscribeBuilder::via`] limits the carriers.
    /// [`Via`] lists the outcome of every combination. Awaiting the builder is
    /// cancellation safe: a dial it started continues for other callers.
    ///
    /// In MoQ the publisher offers its broadcast by publishing it into this
    /// node, so the publisher's grant must let it publish the path. A read
    /// with a publisher lets the publisher publish the path, and the paths
    /// beneath it, until the read ends, even where the
    /// [policy](crate::NodeConfig::with_policy) grants it nothing: in its own
    /// spot, and outside every peer area. So two nodes read each other with
    /// the default policy, and a peer announces into this node nothing it
    /// does not read, unless the policy grants more. That never happens with
    /// [`Via::Relays`], never for a non-member where a peer group lives, and
    /// never widens a session that the policy rejected or whose grant
    /// expired. A read with [`Via::Direct`] waits, while the session lasts,
    /// for a path the publisher has not announced yet, and lets the publisher
    /// announce it while it waits. Outside every peer area the claim covers a
    /// whole subtree: a read of `spaces` from Mallory lets her announce any
    /// path beneath `spaces` into the route table while the read lives, so a
    /// read without a publisher beneath it may take her routes.
    ///
    /// The [crate docs](crate) explain the trust model.
    ///
    /// # Errors
    ///
    /// Awaiting the builder fails with:
    ///
    /// - [`Error::Moq`] or [`Error::InvalidPath`] for a path that cannot be
    ///   published, as [`publish`](Self::publish) does.
    /// - [`Error::PublisherMismatch`] if [`SubscribeBuilder::from`] names a
    ///   peer other than the one whose spot holds the path.
    /// - [`Error::CannotRedial`] for [`SubscribeBuilder::redial`] on a read
    ///   that never dials.
    /// - [`Error::NoRoute`] if the [`Via`] allows no way to reach the path,
    ///   such as [`Via::Direct`] on a path in no spot and without a named
    ///   publisher, [`Via::Relays`] without an attached media relay that may
    ///   serve the path, such as for a named publisher of a path inside a
    ///   peer area that lies in no spot, or a path in a group's peer area
    ///   that lies in no spot.
    /// - [`Error::Transport`] if the publisher cannot be dialed and no media
    ///   relay can stand in.
    /// - [`Error::NotGranted`] if the publisher's grant does not let it
    ///   publish the path and no media relay can stand in.
    /// - [`Error::NotAnnounced`] if the publisher's session ends before it
    ///   announces the path.
    /// - [`Error::Unresolved`] if the route table refuses the path.
    /// - [`Error::ShutDown`] once the node has shut down.
    ///
    /// [`Via`]: crate::Via
    /// [`Via::Direct`]: crate::Via::Direct
    /// [`Via::Relays`]: crate::Via::Relays
    pub fn subscribe(
        &self,
        path: impl TryInto<Path, Error: Into<moq_net::Error>>,
    ) -> SubscribeBuilder<'_> {
        SubscribeBuilder::new(self, crate::error::to_path(path))
    }

    /// Returns a builder that subscribes to the broadcast `ticket` names, from the ticket's peer.
    ///
    /// The same as `node.subscribe(ticket.path()).from(ticket.publisher())`,
    /// so this node's peer areas decide the outcome:
    ///
    /// - If the path lies in another peer's spot, the read fails with
    ///   [`Error::PublisherMismatch`].
    /// - If it lies inside a peer area in no spot, such as `live/x/cam`, in a
    ///   reserved prefix, or above a peer area, such as `rooms`, no peer
    ///   publishes there, so the read takes no media relay and fails unless
    ///   the ticket names this node.
    /// - Otherwise, in the publisher's spot or where the path lies neither in
    ///   nor above a peer area or reserved prefix, the read lets the ticket's
    ///   publisher publish the path, and the paths beneath it, while it reads,
    ///   and takes the publisher's own sessions and the media relays
    ///   [trusted](crate::MediaRelayConfig::with_trusted_prefix) for the path.
    ///   Outside every peer area no media relay is trusted by default, so the
    ///   read goes over the publisher's sessions, and with
    ///   [`Via::Relays`](crate::Via::Relays) it fails with [`Error::NoRoute`]
    ///   until one is.
    ///
    /// The broadcast is then the publisher's, or the one that a media relay
    /// trusted for the path serves there, whose operator you trust to let
    /// only the right party publish there. To take any route without a
    /// publisher, subscribe to `ticket.path()` without
    /// [`from`](crate::SubscribeBuilder::from).
    ///
    /// # Errors
    ///
    /// Awaiting the builder fails as [`subscribe`](Self::subscribe) does.
    pub fn subscribe_ticket(&self, ticket: &BroadcastTicket) -> SubscribeBuilder<'_> {
        self.subscribe(ticket.path().clone())
            .from(ticket.publisher())
    }

    /// Returns the peer whose direct session announced the routes tagged with `hop`.
    ///
    /// Every route in the [route table](Self::route_table) records the link it
    /// arrived on as its hop,
    /// [`RouteInfo::peer_node`](origin::RouteInfo::peer_node). The node sets
    /// the hop itself, so a peer cannot forge it. Use this to check who
    /// announced a route: a route whose hop maps to `peer` came from `peer`
    /// itself. Returns `None` for a media relay's hop, and for a hop of no
    /// current link.
    #[must_use]
    pub fn direct_peer(&self, hop: NodeId) -> Option<EndpointId> {
        let state = self.shared.state.lock().expect("poisoned");
        let link = state.link_with_hop(hop)?;
        state.links.get(&link)?.peer().copied()
    }

    /// Returns the route table.
    ///
    /// [`subscribe`](Self::subscribe) looks paths up in this table, and its
    /// [`announced`](origin::Consumer::announced) stream lists the paths it
    /// routes. A route here proves little about who published it: a media
    /// relay link may announce any path outside the ungrouped peer areas and
    /// reserved prefixes it is not trusted for, this node's own paths and
    /// groups' peer areas included, and a read may let its publisher announce
    /// a path outside every peer area. A subscription checks where its route
    /// came from. Where it matters, a reader of the table itself checks
    /// [`direct_peer`](Self::direct_peer) of the route's hop.
    #[must_use]
    pub fn route_table(&self) -> origin::Consumer {
        self.shared.table.consume()
    }

    /// Returns the session with `peer`, dialing if there is none.
    ///
    /// Concurrent calls share one dial, which continues if this future is
    /// dropped. The dialer's half of the handshake completes before the peer
    /// decides whether to admit it, so a peer that refuses usually closes the
    /// session right after this returns. [`Session::closed`] then says why.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Rejected`] if this node's policy rejects the peer,
    /// [`Error::Transport`] if the dial fails, [`Error::Refused`] if a peer on
    /// an older protocol version refuses during the handshake, and
    /// [`Error::ShutDown`] once the node has shut down. A handshake that takes
    /// longer than [`HANDSHAKE_TIMEOUT`](crate::HANDSHAKE_TIMEOUT) fails with
    /// [`Error::Moq`].
    pub async fn connect(&self, peer: impl Into<EndpointAddr>) -> Result<Session, Error> {
        self.connect_with_opts(peer, ConnectOpts::default()).await
    }

    /// Returns the session with `peer`, dialing with `options` if there is none.
    ///
    /// An existing session with the peer, or a dial in flight to it, is
    /// returned as it is, and `options` go unused. So a token in `options`
    /// reaches the peer only if you close the existing session first.
    ///
    /// # Errors
    ///
    /// As [`connect`](Self::connect).
    pub async fn connect_with_opts(
        &self,
        peer: impl Into<EndpointAddr>,
        options: ConnectOpts,
    ) -> Result<Session, Error> {
        self.shared.connect(peer.into(), options).await
    }

    /// Creates a peer group on the group's peer area at `root`, such as `rooms/abc`.
    ///
    /// A [peer group](crate::PeerGroup) is a member list, as a room keeps
    /// one. `root` must be one segment beneath the prefix of a
    /// declaration per group, such as `rooms/{group}/{peer}` (see
    /// [`NodeConfig::with_peer_areas`]). Each member may read everything under
    /// the root and publish at its spot `<root>/<its id>/`, and while the
    /// peer group lives no other peer may publish under the root. A root
    /// holds one peer group at a time.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotAGroupPeerArea`] unless `root` is a group's
    /// peer area, with [`Error::RootOverlap`] while another peer group lives
    /// at `root`, and with [`Error::PeerGroupMismatch`] when a publication
    /// already exists under `root`, such as one for a peer group that ended.
    pub fn peer_group(
        &self,
        root: impl TryInto<Path, Error: Into<moq_net::Error>>,
    ) -> Result<PeerGroup, Error> {
        crate::peer_group::create(self, crate::error::to_path(root)?)
    }

    /// Returns the open direct sessions, dialed and accepted, as they change.
    #[must_use]
    pub fn sessions(&self) -> n0_watcher::Direct<Vec<Session>> {
        self.shared.sessions.watch()
    }

    /// Returns a stream of the sessions this node accepts.
    ///
    /// Yields every accepted session open when it is called, then each new
    /// one as it opens, each once, and ends when the node shuts down. It
    /// leaves out the sessions this node dialed, which
    /// [`sessions`](Self::sessions) lists too. It reads the same list, so a
    /// session that opens and closes between two polls may be skipped.
    ///
    /// # Examples
    ///
    /// Serve each peer that connects in a task of its own:
    ///
    /// ```no_run
    /// use n0_future::StreamExt;
    ///
    /// # async fn run(node: iroh_live_node::Node) {
    /// let mut accepted = node.accepted();
    /// while let Some(session) = accepted.next().await {
    ///     tokio::spawn(async move {
    ///         // Serve the peer, until the session ends.
    ///         let reason = session.closed().await;
    ///         println!("{} left: {reason:#}", session.peer());
    ///     });
    /// }
    /// # }
    /// ```
    pub fn accepted(&self) -> impl Stream<Item = Session> + Send + Unpin + 'static {
        /// What the stream keeps from one poll to the next.
        struct State {
            /// Every list of sessions the node publishes.
            lists: n0_watcher::Stream<n0_watcher::Direct<Vec<Session>>>,
            shutdown: CancellationToken,
            /// The links of the accepted sessions already yielded and still listed.
            seen: HashSet<LinkId>,
            /// Accepted sessions not yielded yet.
            pending: VecDeque<Session>,
        }
        let state = State {
            lists: self.shared.sessions.watch().stream(),
            shutdown: self.shared.shutdown.clone(),
            seen: HashSet::new(),
            pending: VecDeque::new(),
        };
        Box::pin(stream::unfold(state, |mut state| async move {
            loop {
                if let Some(session) = state.pending.pop_front() {
                    return Some((session, state));
                }
                let sessions = tokio::select! {
                    sessions = state.lists.next() => sessions?,
                    () = state.shutdown.cancelled() => return None,
                };
                let listed: HashSet<LinkId> =
                    sessions.iter().map(|session| session.inner.link).collect();
                state.seen.retain(|link| listed.contains(link));
                for session in sessions {
                    if session.direction() == Direction::Accepted
                        && state.seen.insert(session.inner.link)
                    {
                        trace!(
                            peer = %session.peer().fmt_short(),
                            link = %session.inner.link,
                            "yielding accepted session"
                        );
                        state.pending.push_back(session);
                    }
                }
            }
        }))
    }

    /// Attaches the node to the media relay at `config.url`, redialing it with backoff.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidRelayUrl`] for a URL other than
    /// `iroh://<endpoint-id>/`, such as an `https://` one, since a node
    /// attaches to media relays over iroh only, with
    /// [`Error::InvalidTrustedPrefix`] for a
    /// [trusted prefix](MediaRelayConfig::with_trusted_prefix) the node cannot
    /// honour, and with [`Error::ShutDown`] once the node has shut down.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn attach_relay(&self, config: MediaRelayConfig) -> Result<MediaRelayLink, Error> {
        relay::attach(self, config)
    }

    /// Shuts the node down for every clone.
    ///
    /// Closes every session, detaches media relays and withdraws publications.
    /// Gives sessions a short grace to tell their peers, so the endpoint can
    /// be closed once this returns. Idempotent. Not cancellation safe: call it
    /// again to finish.
    ///
    /// A node [mounted](Self::mount) on a router shuts down with
    /// `Router::shutdown`, which calls this before it closes the endpoint, so
    /// there is no need to call both. Call it for a node without a router, or
    /// to stop the node while the router's other protocols keep running.
    pub async fn shutdown(&self) {
        // Set first, so a racing publish or attach fails instead of being
        // added and then cleared.
        self.shared.state.lock().expect("poisoned").closed = true;
        self.shared.shutdown.cancel();
        self.tasks.shutdown_relays().await;
        let mut done = self.shared.done.watch();
        while !done.get() {
            if done.updated().await.is_err() {
                break;
            }
        }
    }
}

impl ProtocolHandler for Node {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        // Covers an accept loop of the caller's own, which skips `mount`.
        self.shared.mounted.store(true, Ordering::Relaxed);
        admission::accept(&self.shared, connection)
            .await
            .map_err(AnyError::from)?;
        Ok(())
    }

    /// Shuts the node down with the router, as [`Node::shutdown`] does.
    async fn shutdown(&self) {
        // Resolves to the inherent method.
        Self::shutdown(self).await;
    }
}

impl Shared {
    /// Returns the session with `peer`, dialing if there is none, for [`Node::connect_with_opts`].
    pub(crate) async fn connect(
        &self,
        peer: EndpointAddr,
        options: ConnectOpts,
    ) -> Result<Session, Error> {
        if self.shutdown.is_cancelled() {
            return Err(e!(Error::ShutDown));
        }
        let (reply, reply_rx) = oneshot::channel();
        self.actor
            .send(ActorMessage::Connect {
                peer,
                options,
                reply,
            })
            .await
            .map_err(|_| e!(Error::ShutDown))?;
        reply_rx.await.map_err(|_| e!(Error::ShutDown))?
    }

    /// Hands an established session to the actor, which runs it.
    pub(crate) async fn register(&self, parts: SessionParts) -> Result<Session, Error> {
        let (reply, reply_rx) = oneshot::channel();
        self.actor
            .send(ActorMessage::Register {
                parts: Box::new(parts),
                reply,
            })
            .await
            .map_err(|_| e!(Error::ShutDown))?;
        reply_rx.await.map_err(|_| e!(Error::ShutDown))
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;
    use crate::{Publication, SessionRequest, policy::PeerRequest};

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    fn prefix(text: &str) -> Prefix {
        text.parse().expect("a prefix")
    }

    /// Returns the session grant `node` gives `peer` when it connects, or `None` if the policy rejects it.
    fn session_grant(node: &Node, peer: EndpointId) -> Option<Grant> {
        let request = PeerRequest::new(peer, SessionRequest::default(), policy::Event::Connect);
        let decided =
            n0_future::future::block_on(admission::decide(&node.shared, &request)).ok()?;
        let state = node.shared.state.lock().expect("poisoned");
        Some(state.session_grant_for(&peer, Some(decided)))
    }

    async fn spawn_node(config: NodeConfig) -> Node {
        Node::new(crate::test_util::endpoint().await, config)
    }

    #[test]
    fn peer_areas_without_the_home_area_are_refused() {
        let err = NodeConfig::default()
            .with_peer_areas(PeerAreas::new())
            .expect_err("live is the home");
        assert!(matches!(err, Error::InvalidPeerArea { .. }), "{err:#}");
        let fleet = PeerAreas::new()
            .with_area(PeerArea::new(prefix("fleet")))
            .expect("one area");
        NodeConfig::default()
            .with_home_area(prefix("fleet"))
            .and_then(|config| config.with_peer_areas(fleet))
            .expect("the home first, then the declarations");
    }

    #[test]
    fn a_home_area_that_overlaps_a_declaration_is_refused() {
        let err = NodeConfig::default()
            .with_home_area(prefix("live/eu"))
            .expect_err("live and live/eu overlap");
        assert!(matches!(err, Error::PeerAreaOverlap { .. }), "{err:#}");
        NodeConfig::default()
            .with_home_area(prefix("live"))
            .expect("declaring live again changes nothing");
        let err = NodeConfig::default()
            .with_home_area(Prefix::all())
            .expect_err("an empty home");
        assert!(matches!(err, Error::InvalidPeerArea { .. }), "{err:#}");
    }

    #[tokio::test]
    async fn a_home_area_moves_publish_tickets_and_owners() {
        let node = spawn_node(
            NodeConfig::default()
                .with_home_area(prefix("stage"))
                .expect("apart from live"),
        )
        .await;
        let (peer, other) = (id(), id());
        let cam: Publication = node.publish("cam").build().expect("publish");
        assert_eq!(cam.path().as_str(), format!("stage/{}/cam", node.id()));
        let own = node
            .ticket_for(peer, "cam")
            .expect("a ticket")
            .path()
            .clone();
        assert_eq!(own.as_str(), format!("stage/{peer}/cam"));
        let areas = node.peer_areas();
        assert!(areas.owns_ungrouped_spot(&peer, own.as_str()));
        assert!(!areas.owns_ungrouped_spot(&other, own.as_str()));
        assert!(
            areas.owns_ungrouped_spot(&peer, &format!("live/{peer}/cam")),
            "live/{{peer}} stays declared beside the home"
        );
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_default_node_lets_a_peer_publish_nothing() {
        let node = spawn_node(NodeConfig::default()).await;
        let grant = session_grant(&node, id()).expect("admitted");
        assert!(grant.publish.is_empty(), "{grant:?}");
        assert!(grant.allows_subscribe("anything"));
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_grant_of_an_area_keeps_each_peer_to_its_spot() {
        let config = NodeConfig::default()
            .with_home_area(prefix("stage"))
            .expect("apart from live")
            .with_policy(policy::Open(Grant::publish_under(prefix("stage"))));
        let node = spawn_node(config).await;
        let (peer, other) = (id(), id());
        let grant = session_grant(&node, peer).expect("admitted");
        assert!(grant.allows_publish(&format!("stage/{peer}/cam")));
        assert!(!grant.allows_publish(&format!("stage/{other}/cam")));
        assert!(!grant.allows_publish(&format!("live/{peer}/cam")));
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_grant_outside_the_peer_areas_stays_whole() {
        let studio = Grant::subscribe_only()
            .with_publish_prefix("studio")
            .expect("a prefix");
        let config = NodeConfig::default()
            .with_policy(policy::Open(studio).filter(|request| request.token().is_none()));
        let node = spawn_node(config).await;
        let (peer, other) = (id(), id());
        let grant = session_grant(&node, peer).expect("admitted");
        assert!(grant.allows_publish("studio/cam"));
        assert!(!grant.allows_publish(&format!("live/{peer}/cam")));
        assert!(!grant.allows_publish(&format!("live/{other}/cam")));
        node.shutdown().await;
    }

    /// A grant above a peer area is a rejection at the decision, never a cut.
    #[tokio::test]
    async fn a_grant_above_a_peer_area_is_a_rejection() {
        let studio = PeerAreas::default()
            .with_area(PeerArea::new(prefix("studio/a")))
            .expect("apart");
        for above in [
            Grant::everything(),
            Grant::subscribe_only()
                .with_publish_prefix("studio")
                .expect("a prefix"),
        ] {
            let config = NodeConfig::default()
                .with_peer_areas(studio.clone())
                .expect("declares live")
                .with_policy(policy::Open(above.clone()));
            let node = spawn_node(config).await;
            assert_eq!(session_grant(&node, id()), None, "{above:?}");
            node.shutdown().await;
        }
    }

    #[tokio::test]
    async fn a_reserved_prefix_has_no_owner() {
        let areas = PeerAreas::default()
            .with_reserved(prefix("fleet"))
            .expect("apart");
        let node = spawn_node(NodeConfig::default().with_peer_areas(areas).expect("live")).await;
        let peer = id();
        let areas = node.peer_areas();
        assert_eq!(areas.owner_of(&format!("fleet/{peer}/cam")), None);
        assert!(areas.owns_ungrouped_spot(&peer, &format!("live/{peer}/cam")));
        let cam: Publication = node.publish("cam").build().expect("publish");
        assert_eq!(cam.path().as_str(), format!("live/{}/cam", node.id()));
        node.shutdown().await;
    }
}
