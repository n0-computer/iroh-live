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
use moq_net::{NodeId, Path, origin};
use n0_error::{AnyError, e};
use n0_future::{Stream, StreamExt, stream, task::AbortOnDropHandle};
use n0_watcher::{Watchable, Watcher};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, info, info_span, trace, warn};

use crate::{
    BroadcastTicket, ConnectOpts, Direction, Error, Grant, LinkId, LivePaths, MediaRelayConfig,
    MediaRelayLink, PathConvention, PublishBuilder, Session, SubscribeBuilder,
    actor::{Actor, ActorMessage},
    admission,
    handshake::SessionParts,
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
    /// The convention that names this node's broadcasts, set by [`with_paths`](Self::with_paths).
    #[debug("{paths:?}")]
    paths: Arc<dyn PathConvention>,
    /// Whether every session this node dials is in the media relay role, set by [`with_media_relay_role`](Self::with_media_relay_role).
    media_relay_role: bool,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            policy: None,
            decide_timeout: DECIDE_TIMEOUT,
            table: None,
            paths: Arc::new(LivePaths::default()),
            media_relay_role: false,
        }
    }
}

impl NodeConfig {
    /// Returns this configuration with `policy` deciding which peers may connect, and their grants.
    ///
    /// The node adds each admitted peer's own paths, `live/<its id>/...` with
    /// the default [`LivePaths`], to what the policy grants, so even a
    /// subscribe-only policy lets every admitted peer publish there, and ring
    /// a call service. It then cuts what the grant lets a peer publish down to
    /// its [ownership rule](Self::with_paths). With the default
    /// [`LivePaths`], [`Grant::everything`] lets a peer publish under `live/`
    /// only at `live/<its id>/...`, and anywhere outside `live/` and the roots
    /// of peer groups. A node in the
    /// [media relay role](Self::with_media_relay_role) adds no own paths.
    /// Outside that role, a policy cannot keep an admitted peer from its own
    /// paths: only rejecting the peer does. Whatever the grant, each peer
    /// session may hold at most 1,024 announcements.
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
    /// [`Grant::subscribe_only`]: every peer may subscribe to anything and
    /// publish at its own paths only.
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
    /// cluster origin. Every admitted peer may announce its own paths into the
    /// node, so a shared table passes those announcements on to whatever else
    /// reads it, unless the node is in the
    /// [media relay role](Self::with_media_relay_role). The caller runs its driver. The node serves its links
    /// only the table's local view, which hides the routes of handles tagged
    /// [`Link::Peer`](origin::Link::Peer) or
    /// [`Link::Upstream`](origin::Link::Upstream).
    #[must_use]
    pub fn with_route_table(mut self, table: origin::Producer) -> Self {
        self.table = Some(table);
        self
    }

    /// Returns this configuration with `paths` naming the node's broadcasts and their owners.
    ///
    /// [`Node::publish`] and [`Node::path_for`] place a name with the
    /// convention, [`LivePaths`] by default. The convention is also the node's
    /// *ownership rule*: inside its
    /// [domain](crate::PathOwnership::domain), such as `live/`, a peer may
    /// publish only at the paths it owns, whatever the policy grants.
    ///
    /// A convention names an owner for each of its paths. Publish at paths
    /// without an owner, such as a shared space that a token grants, with
    /// [`Node::publish_at`]. Pair the convention with a
    /// [`Reserved`](crate::Reserved) rule to keep every peer out of an area.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::{LivePaths, NodeConfig, Reserved};
    ///
    /// let config = NodeConfig::default().with_paths(LivePaths::with_root("fleet".parse()?))?;
    /// // The default live paths, and no peer may publish under `studio`.
    /// let reserved =
    ///     NodeConfig::default().with_paths((LivePaths::default(), Reserved("studio".parse()?)))?;
    /// # drop((config, reserved));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidConvention`] when
    /// [`check_rule`](moq_ext_access::check_rule) refuses the convention, for
    /// example because it gives a peer paths outside its domain, and with
    /// [`Error::InvalidPath`] when it makes no path of a name, as with a root
    /// too deep to hold an id and a name.
    pub fn with_paths(mut self, paths: impl PathConvention) -> Result<Self, Error> {
        // Any id can stand in for every peer, as when the media relay checks
        // its rule.
        let sample = iroh::SecretKey::from_bytes(&[1; 32]).public();
        // Checked first, since the own paths of a convention that makes no
        // path of a name may not form a valid prefix either.
        paths.path_for(sample, "name")?;
        moq_ext_access::check_rule(&paths, &sample)
            .map_err(|source| e!(Error::InvalidConvention { source }))?;
        self.paths = Arc::new(paths);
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
    ///
    /// Such a node turns own paths off, since its route table is shared with
    /// what it serves: a peer then publishes only what the policy grants and
    /// the one path this node is reading from it, for as long as it reads.
    #[must_use]
    pub fn with_media_relay_role(mut self) -> Self {
        self.media_relay_role = true;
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
    /// The peers whose sessions the application asked to re-decide, until the actor takes them.
    pub(crate) reauth_requests: Mutex<reauth::Requests>,
    /// Wakes the actor for new [`reauth_requests`](Self::reauth_requests).
    pub(crate) reauth_notify: Notify,
    /// The convention that names this node's broadcasts, and decides which paths a peer may claim.
    pub(crate) paths: Arc<dyn PathConvention>,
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
            reauth_requests: Mutex::new(reauth::Requests::default()),
            reauth_notify: Notify::new(),
            paths: config.paths.clone(),
            table,
            state: Mutex::new(State::new(config.paths, !config.media_relay_role)),
            sessions: Watchable::new(Vec::new()),
            actor: actor_tx,
            shutdown: CancellationToken::new(),
            done: Watchable::new(false),
            mounted: AtomicBool::new(false),
            warned_unreachable: AtomicBool::new(false),
            warned_refused_accept: AtomicBool::new(false),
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

    /// Returns the grant the policy decided for the newest session with `peer` that holds one.
    ///
    /// This is the policy's own decision, before the node adds the peer's
    /// own paths and applies its ownership rule. Outside tests, use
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
    /// The node's [path convention](NodeConfig::with_paths) places the name,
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
    /// Use it for a path that the node's convention does not place, such as a
    /// shared space that a token grants. Otherwise it works as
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

    /// Returns a ticket for `peer`'s broadcast `name`, at the path this node's convention gives it.
    ///
    /// Does not check that anything is published there.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] for a name that is empty or holds a
    /// `/`, and if the convention makes no path of it.
    pub fn ticket_for(&self, peer: EndpointId, name: &str) -> Result<BroadcastTicket, Error> {
        let path = self.path_for(peer, name)?;
        Ok(BroadcastTicket::at(peer, path))
    }

    /// Returns the path of `peer`'s broadcast `name` under this node's convention.
    ///
    /// The same as [`paths`](Self::paths)`().path_for(peer, name)`, after a
    /// check of `name`. Does not check that anything is published there.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] for a name that is empty or holds a
    /// `/`, and if the convention makes no path of it.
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
        crate::publish::check_name(name)?;
        self.shared.paths.path_for(peer, name)
    }

    /// Returns the convention that names this node's broadcasts.
    ///
    /// See [`NodeConfig::with_paths`].
    #[must_use]
    pub fn paths(&self) -> &dyn PathConvention {
        &*self.shared.paths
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
    /// By default the publisher is the path's owner, such as Bob for
    /// `live/<bob>/cam`, and the read takes any carrier allowed for it.
    /// [`SubscribeBuilder::from`] names the publisher of a path nobody owns,
    /// and [`SubscribeBuilder::via`] limits the carriers. [`Via`] lists the
    /// outcome of every combination.
    /// Awaiting the builder is cancellation safe: a dial it started continues
    /// for other callers.
    ///
    /// In MoQ the publisher offers its broadcast by publishing it into this
    /// node, so the publisher's grant must let it publish the path. A node
    /// grants every peer its own paths. On a node in the
    /// [media relay role](crate::NodeConfig::with_media_relay_role), which
    /// grants none, a subscription to a path the publisher owns under the
    /// node's convention lets the publisher publish that path until the
    /// subscription ends, even where the
    /// [policy](crate::NodeConfig::with_policy) grants it nothing. That never
    /// happens with [`Via::Relays`] or under a peer group's root, and never
    /// widens a session that the policy rejected or whose grant expired.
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
    ///   peer other than the path's owner.
    /// - [`Error::CannotRedial`] for [`SubscribeBuilder::redial`] on a read
    ///   that never dials.
    /// - [`Error::NoRoute`] if the [`Via`] allows no way to reach the path,
    ///   such as [`Via::Direct`] on a path with no owner and no named
    ///   publisher, [`Via::Relays`] without an attached media relay that
    ///   may serve the path, or [`Via::Relays`] on a path no peer owns when
    ///   the read names its publisher.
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
    /// so this node's path convention decides the outcome:
    ///
    /// - If the convention gives the ticket's path to another peer, the read
    ///   fails with [`Error::PublisherMismatch`].
    /// - If it gives the path to the ticket's publisher, the publisher may
    ///   publish there as its own path, and media relays may vouch for it.
    /// - If the path is outside the convention, the read goes over the
    ///   publisher's sessions only, and this node's policy must let the
    ///   publisher publish there.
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
    /// routes. A route here proves nothing about who published it: a media
    /// relay link may announce any path, this node's own paths and paths
    /// under peer group roots included. A subscription checks where its route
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

    /// Creates a peer group that shares the paths under `root`, such as `rooms/abc`.
    ///
    /// A [peer group](crate::PeerGroup) is a member list, as a room or a call
    /// keeps one. Each member may read everything under the root
    /// and publish under `<root>/<its id>/`, and no other peer may publish
    /// under the root. A root holds one peer group at a time.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::RootOverlap`] when `root` covers, lies under or is
    /// another peer group's root or the domain of the node's path convention,
    /// such as `live`,
    /// [`Error::PeerGroupMismatch`] when a publication already exists
    /// under `root`, such as one for a peer group that ended, and
    /// [`Error::InvalidPath`] when `root` leaves no room for a member's id
    /// and a name.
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
    /// attaches to media relays over iroh only, and with [`Error::ShutDown`]
    /// once the node has shut down.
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
    use moq_ext_access::PathOwnership;
    use moq_net::{Path, Prefixes};

    use super::*;
    use moq_ext_access::owns_path;

    use crate::{
        Publication, Reserved, SessionRequest, policy::PeerRequest, test_util::StagePaths,
    };

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    /// Returns the session grant `node` gives `peer` when it connects, or `None` if the policy rejects it.
    fn session_grant(node: &Node, peer: EndpointId) -> Option<Grant> {
        let request = PeerRequest::new(peer, SessionRequest::default(), policy::Event::Connect);
        let decided =
            n0_future::future::block_on(DynPolicy::decide(&*node.shared.policy, &request)).ok()?;
        let state = node.shared.state.lock().expect("poisoned");
        Some(state.session_grant_for(&peer, Some(decided)))
    }

    async fn spawn_node(config: NodeConfig) -> Node {
        Node::new(crate::test_util::endpoint().await, config)
    }

    /// [`StagePaths`] with an empty domain, so the clamp would keep every grant whole.
    #[derive(Debug)]
    struct NoDomain;

    impl PathConvention for NoDomain {
        fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
            StagePaths.path_for(publisher, name)
        }
    }

    impl PathOwnership<EndpointId> for NoDomain {
        fn domain(&self) -> Prefixes {
            Prefixes::new()
        }

        fn owned_paths(&self, peer: &EndpointId, within: &Prefixes) -> Prefixes {
            StagePaths
                .owned_paths(peer, &Prefixes::all())
                .intersect(within)
        }

        fn owner_of(&self, path: &str) -> Option<EndpointId> {
            StagePaths.owner_of(path)
        }
    }

    #[test]
    fn a_convention_whose_domain_misses_own_paths_is_refused() {
        let err = NodeConfig::default()
            .with_paths(NoDomain)
            .expect_err("own paths outside the domain");
        assert!(matches!(err, Error::InvalidConvention { .. }), "{err:#}");
    }

    /// A pair whose rules govern overlapping domains may disagree on who owns a path.
    #[test]
    fn a_pair_of_overlapping_rules_is_refused() {
        let eu = LivePaths::with_root("live/eu".parse().expect("a prefix"));
        let err = NodeConfig::default()
            .with_paths((LivePaths::default(), eu))
            .expect_err("live and live/eu overlap");
        assert!(matches!(err, Error::InvalidConvention { .. }), "{err:#}");
    }

    /// Returns a root of `depth` segments.
    fn root_of_depth(depth: usize) -> String {
        vec!["x"; depth].join("/")
    }

    /// A root takes at most two segments fewer than a path: one for the id, one for the name.
    #[test]
    fn a_root_without_room_for_an_id_and_a_name_is_refused() {
        let paths = |depth| LivePaths::with_root(root_of_depth(depth).parse().expect("a prefix"));
        NodeConfig::default()
            .with_paths(paths(Path::MAX_PARTS - 2))
            .expect("room for an id and a name");
        for depth in [Path::MAX_PARTS - 1, Path::MAX_PARTS] {
            let err = NodeConfig::default()
                .with_paths(paths(depth))
                .expect_err("no room for an id and a name");
            assert!(matches!(err, Error::InvalidPath { .. }), "{err:#}");
        }
    }

    /// A peer group root needs room for a member's id and a name too.
    #[tokio::test]
    async fn a_peer_group_root_without_room_for_an_id_and_a_name_is_refused() {
        let node = spawn_node(NodeConfig::default()).await;
        let group = node
            .peer_group(root_of_depth(Path::MAX_PARTS - 2).as_str())
            .expect("room for an id and a name");
        drop(group);
        let err = node
            .peer_group(root_of_depth(Path::MAX_PARTS - 1).as_str())
            .expect_err("no room for an id and a name");
        assert!(matches!(err, Error::InvalidPath { .. }), "{err:#}");
    }

    #[tokio::test]
    async fn with_paths_moves_publish_tickets_and_own_paths() {
        let node = spawn_node(
            NodeConfig::default()
                .with_paths(StagePaths)
                .expect("a valid convention"),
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

        let rule = &*node.shared.paths;
        assert!(owns_path(rule, &peer, own.as_str()), "its own stage path");
        assert!(
            !owns_path(rule, &other, own.as_str()),
            "another peer's stage path"
        );
        assert!(
            !owns_path(rule, &peer, &format!("live/{peer}/cam")),
            "outside the convention's domain nobody owns a path"
        );
        node.shutdown().await;
    }

    #[tokio::test]
    async fn own_paths_open_the_convention_and_nothing_else() {
        let config = NodeConfig::default()
            .with_paths(StagePaths)
            .expect("a valid convention");
        let node = spawn_node(config).await;
        let (peer, other) = (id(), id());

        let grant = session_grant(&node, peer).expect("admitted");
        assert!(grant.allows_publish(&format!("stage/{peer}/cam")));
        assert!(!grant.allows_publish(&format!("stage/{other}/cam")));
        assert!(!grant.allows_publish(&format!("live/{peer}/cam")));
        assert!(grant.allows_subscribe("anything"));
        node.shutdown().await;

        let relay = spawn_node(NodeConfig::default().with_media_relay_role()).await;
        let grant = session_grant(&relay, peer).expect("admitted");
        assert!(!grant.allows_publish(&format!("live/{peer}/cam")));
        relay.shutdown().await;
    }

    #[tokio::test]
    async fn own_paths_add_to_any_policy_they_admit_with() {
        let studio = Grant::subscribe_only()
            .with_publish_prefix("studio")
            .expect("a prefix");
        let config = NodeConfig::default()
            .with_policy(policy::Open(studio).filter(|request| request.token().is_none()));
        let node = spawn_node(config).await;
        let (peer, other) = (id(), id());
        let grant = session_grant(&node, peer).expect("admitted");
        assert!(grant.allows_publish(&format!("live/{peer}/cam")));
        assert!(grant.allows_publish("studio/cam"));
        assert!(!grant.allows_publish(&format!("live/{other}/cam")));
        node.shutdown().await;
    }

    #[tokio::test]
    async fn only_the_convention_names_an_owner() {
        let (alice, bob) = (id(), id());
        let node = spawn_node(NodeConfig::default()).await;
        let rule = &*node.shared.paths;

        let live = format!("live/{bob}/{alice}/cam");
        assert!(
            owns_path(rule, &bob, &live),
            "the live paths name bob, though a segment is alice's id"
        );
        assert!(!owns_path(rule, &alice, &live), "the live paths name bob");
        for inside in [format!("live/{bob}"), format!("live/x/{bob}/cam")] {
            assert!(
                !owns_path(rule, &bob, &inside),
                "{inside}: inside the live domain, the live paths name no owner"
            );
        }
        assert!(
            !owns_path(rule, &bob, &format!("other/{bob}/cam")),
            "outside the domain nobody owns a path"
        );
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_reserved_area_has_no_owner() {
        let fleet = Reserved("fleet".parse().expect("a prefix"));
        let node = spawn_node(
            NodeConfig::default()
                .with_paths((LivePaths::default(), fleet))
                .expect("a valid convention"),
        )
        .await;
        let peer = id();
        let rule = &*node.shared.paths;
        assert!(
            !owns_path(rule, &peer, &format!("fleet/{peer}/cam")),
            "nobody owns the reserved area"
        );
        assert!(
            owns_path(rule, &peer, &format!("live/{peer}/cam")),
            "the live paths still name the peer"
        );
        let cam: Publication = node.publish("cam").build().expect("publish");
        assert_eq!(cam.path().as_str(), format!("live/{}/cam", node.id()));
        node.shutdown().await;
    }
}
