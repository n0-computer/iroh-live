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
use moq_net::{Path, origin};
use n0_error::{AnyError, e};
use n0_future::{Stream, StreamExt, stream, task::AbortOnDropHandle};
use n0_watcher::{Watchable, Watcher};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span, trace, warn};

use crate::{
    BroadcastTicket, ConnectOptions, Direction, Error, Grant, LinkId, LivePaths, PathConvention,
    PathOwnership, PublishBuilder, RelayConfig, RelayLink, Session, Subscription,
    actor::{Actor, ActorMessage},
    admission,
    handshake::{Hop, SessionParts},
    paths::NodePaths,
    peer_group::{PeerGroup, PeerGroupOptions},
    policy::{self, Authorization, DynPolicy, Policy},
    reauth, relay, route,
    state::State,
};

/// How [`Node::subscribe`] reaches a path the route table has no route to yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Dials the publisher and waits for it to announce the path.
    ///
    /// A media relay route that is in the table, or arrives during the dial, also
    /// resolves the path.
    Direct(EndpointId),
    /// Waits for an attached media relay to route the path.
    Relays,
    /// Dials the publisher and waits on media relays at the same time.
    Both(EndpointId),
}

/// How long the node waits for its policy by default.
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
    /// Decides who may hold a session with the node, and with which rights.
    ///
    /// The node asks it when it accepts a session, after the peer's MoQ
    /// SETUP, and before it dials a peer. A rejection closes an accepted
    /// session with the rejection's code, and fails a dial with
    /// [`Error::Rejected`]. Each session is decided on its own, with the
    /// request and token it opened with, so a peer's second session asks
    /// the policy again.
    ///
    /// The node asks again about a live session when its authorization
    /// expires and on [`Node::reauthorize`], with
    /// [`Event::Reauthorize`](policy::Event::Reauthorize). An expired
    /// session may do nothing until the new decision applies.
    ///
    /// `None` is [`policy::Open`] with [`Grant::subscribe_only`]: every peer
    /// may subscribe to anything and publish nothing.
    pub policy: Option<Arc<dyn DynPolicy<EndpointId>>>,
    /// How long the node waits for each decision of its policy.
    ///
    /// A decision that takes longer is a rejection with
    /// [`moq_net::Error::Timeout`]. The default is [`DECIDE_TIMEOUT`]. Raise it
    /// when a person answers, as with a [`policy::Queue`].
    ///
    /// When the node asks again about a live session, a timeout or a full
    /// queue ([`moq_net::Error::TooManyRequests`]) is no rejection: the
    /// session keeps its authorization, and the node asks again later.
    pub decide_timeout: Duration,
    /// A route table to use instead of a new one, such as a media relay's cluster origin.
    ///
    /// The caller runs its driver. The node serves the table's local view,
    /// which hides routes from handles tagged [`Link::Peer`](origin::Link::Peer)
    /// or [`Link::Upstream`](origin::Link::Upstream). `None` creates a table
    /// under the hop derived from the endpoint id.
    #[debug("{}", table.is_some())]
    pub table: Option<origin::Producer>,
    /// The convention that names this node's broadcasts.
    ///
    /// The node's paths for `name` and its peers' follow it, and so do ticket
    /// claims: a peer owns what the convention says it owns. The default is
    /// [`LivePaths::default()`], which is `live/<id>/<name>`.
    #[debug("{paths:?}")]
    pub paths: Arc<dyn NodePaths>,
    /// Ownership rules added to the convention's own.
    ///
    /// A ticket claim follows the first of [`paths`](Self::paths) and these
    /// rules that names an owner for the path. A path in the domain of one
    /// of them that none names an owner for belongs to no one. Only a path
    /// outside every domain falls back to the generic rule: a path is a
    /// peer's when exactly one of its segments is the peer's endpoint id.
    pub path_ownership: Vec<Arc<dyn PathOwnership<EndpointId>>>,
    /// Whether peers may publish into this node at the paths they own.
    ///
    /// With it, and no [`policy`](Self::policy), the node admits every peer
    /// with [`PublishOwnPaths`](policy::PublishOwnPaths) over its
    /// convention and every added rule. An explicit policy wins.
    pub publish_own_paths: bool,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            policy: None,
            decide_timeout: DECIDE_TIMEOUT,
            table: None,
            paths: Arc::new(LivePaths::default()),
            path_ownership: Vec::new(),
            publish_own_paths: false,
        }
    }
}

impl NodeConfig {
    /// Returns this configuration with `policy` deciding who may hold a session.
    ///
    /// It replaces the policy that
    /// [`with_publish_own_paths`](Self::with_publish_own_paths) sets up, and
    /// leaves the ticket claims to the convention and the ownership rules.
    #[must_use]
    pub fn with_policy(mut self, policy: impl Policy<EndpointId>) -> Self {
        self.policy = Some(Arc::new(policy));
        self
    }

    /// Returns this configuration with `timeout` bounding each decision of the policy.
    ///
    /// See [`decide_timeout`](Self::decide_timeout).
    #[must_use]
    pub fn with_decide_timeout(mut self, timeout: Duration) -> Self {
        self.decide_timeout = timeout;
        self
    }

    /// Returns this configuration with `table` as the node's route table.
    ///
    /// See [`table`](Self::table).
    #[must_use]
    pub fn with_table(mut self, table: origin::Producer) -> Self {
        self.table = Some(table);
        self
    }

    /// Names this node's broadcasts with `paths`.
    ///
    /// Ticket claims follow its ownership rule too. A convention that names
    /// no owner, such as a token space, cannot be the node's convention:
    /// publish at its paths one by one instead.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::{LivePaths, NodeConfig};
    ///
    /// let config = NodeConfig::default().with_paths(LivePaths::with_root("fleet".parse()?));
    /// # drop(config);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn with_paths(mut self, paths: impl PathConvention + PathOwnership<EndpointId>) -> Self {
        self.paths = Arc::new(paths);
        self
    }

    /// Adds a rule for which peer owns which paths.
    ///
    /// The rule decides ticket claims in its
    /// [`domain`](PathOwnership::domain), where a path it names no owner for
    /// belongs to no one. See [`path_ownership`](Self::path_ownership).
    #[must_use]
    pub fn with_path_ownership(mut self, rule: impl PathOwnership<EndpointId>) -> Self {
        self.path_ownership.push(Arc::new(rule));
        self
    }

    /// Lets every peer publish into this node at the paths it owns.
    ///
    /// Those are the paths of the node's convention, `live/<peer id>/...` by
    /// default, and the paths of every rule added with
    /// [`with_path_ownership`](Self::with_path_ownership). A one-to-one call
    /// needs it, since the other side publishes its half into this node.
    /// See [`publish_own_paths`](Self::publish_own_paths).
    #[must_use]
    pub fn with_publish_own_paths(mut self) -> Self {
        self.publish_own_paths = true;
        self
    }
}

/// The node's ownership rule: its convention, and every rule added to it.
#[derive(Debug, Clone)]
pub(crate) struct NodeOwnership {
    paths: Arc<dyn NodePaths>,
    added: Vec<Arc<dyn PathOwnership<EndpointId>>>,
}

impl NodeOwnership {
    /// Returns every rule, the convention first.
    fn rules(&self) -> impl Iterator<Item = &dyn PathOwnership<EndpointId>> {
        std::iter::once(&*self.paths as &dyn PathOwnership<EndpointId>)
            .chain(self.added.iter().map(|rule| &**rule))
    }
}

impl PathOwnership<EndpointId> for NodeOwnership {
    fn domain(&self) -> moq_net::Prefixes {
        self.rules().flat_map(|rule| rule.domain()).collect()
    }

    fn owned_paths(&self, peer: &EndpointId) -> moq_net::Prefixes {
        self.rules()
            .flat_map(|rule| rule.owned_paths(peer))
            .collect()
    }

    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        self.rules().find_map(|rule| rule.owner_of(path))
    }
}

/// A MoQ node on an iroh endpoint.
///
/// Cheap to clone, and [`shutdown`](Self::shutdown) ends it for every clone.
/// Mount it on a [`Router`](iroh::protocol::Router) with [`mount`](Self::mount).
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
/// // write tracks into the broadcast in the route table:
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
    /// The re-decides the application asked for, until the actor takes them.
    pub(crate) reauth_requests: Mutex<reauth::Requests>,
    /// Wakes the actor for new [`reauth_requests`](Self::reauth_requests).
    pub(crate) reauth_notify: Notify,
    /// The convention that names this node's broadcasts.
    pub(crate) paths: Arc<dyn NodePaths>,
    /// The node's convention and every added rule, for ticket claims.
    pub(crate) ownership: NodeOwnership,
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
                let (table, driver) = origin::Producer::new(origin::Config::new(Hop::of(&id).id()));
                let task = tokio::spawn(
                    async move {
                        let err = moq_net::time::run(driver).await;
                        debug!(error = %err, "route table finished");
                    }
                    .instrument(info_span!("route_table")),
                );
                (table, Some(AbortOnDropHandle::new(task)))
            }
        };
        let ownership = NodeOwnership {
            paths: config.paths.clone(),
            added: config.path_ownership,
        };
        let policy: Arc<dyn DynPolicy<EndpointId>> = match (config.policy, config.publish_own_paths)
        {
            (Some(policy), publish_own_paths) => {
                if publish_own_paths {
                    warn!("the node's policy replaces the one that with_publish_own_paths sets up");
                }
                policy
            }
            (None, true) => Arc::new(policy::PublishOwnPaths(ownership.clone())),
            (None, false) => Arc::new(policy::Open(Grant::subscribe_only())),
        };
        let (actor_tx, actor_rx) = mpsc::channel(ACTOR_INBOX);
        let shared = Arc::new(Shared {
            endpoint,
            id,
            policy,
            decide_timeout: config.decide_timeout,
            reauth_requests: Mutex::new(reauth::Requests::default()),
            reauth_notify: Notify::new(),
            paths: config.paths,
            ownership,
            table,
            state: Mutex::new(State::default()),
            sessions: Watchable::new(Vec::new()),
            actor: actor_tx,
            shutdown: CancellationToken::new(),
            done: Watchable::new(false),
            mounted: AtomicBool::new(false),
            warned_unreachable: AtomicBool::new(false),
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

    /// Mounts the node on `router` under every ALPN in [`alpns`](crate::alpns).
    ///
    /// Without a router, or an accept loop that hands connections to the
    /// node, the endpoint refuses every incoming connection.
    #[must_use]
    pub fn mount(&self, mut router: RouterBuilder) -> RouterBuilder {
        debug_assert_eq!(
            router.endpoint().id(),
            self.shared.id,
            "the router runs on another endpoint"
        );
        self.shared.mounted.store(true, Ordering::Relaxed);
        for alpn in crate::alpns() {
            router = router.accept(alpn, self.clone());
        }
        router
    }

    /// Returns the endpoint id of the node.
    #[must_use]
    pub fn id(&self) -> EndpointId {
        self.shared.id
    }

    /// Returns the authorization the policy gave the newest session with `peer` that holds one.
    ///
    /// The node decides each session on its own, so two sessions with one
    /// peer may hold different authorizations. [`Session::grant`] reads the
    /// grant of one session, with the ticket claims that widen it. An expired
    /// authorization stays here until the policy decides again, while
    /// [`Session::grant`] already grants nothing. Returns `None` once the peer
    /// has no session, or none that holds an authorization.
    #[must_use]
    pub fn authorization_for(&self, peer: EndpointId) -> Option<Authorization> {
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .newest_authorization(&peer)
            .cloned()
    }

    /// Asks the policy again about every live session with `peer`.
    ///
    /// Call it when state the policy reads changes, such as a
    /// [`filter`](Policy::filter) predicate. The decisions run in the
    /// background: a new authorization replaces a session's, and a
    /// rejection closes that session with its code.
    ///
    /// A session of any peer whose first decision is still running when
    /// this is called is decided again once it registers, and holds nothing
    /// until then, so it never keeps rights from before the call.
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
    /// It does for every peer what [`reauthorize`](Self::reauthorize) does for one.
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

    /// Publishes `name` where this node's convention puts it, by default to every session granted to read it.
    ///
    /// The convention is [`NodeConfig::paths`], `live/<this node's id>/<name>`
    /// unless [`NodeConfig::with_paths`] set another. The builder places the
    /// name elsewhere with [`paths`](PublishBuilder::paths), narrows the audience with
    /// [`to_peers`](PublishBuilder::to_peers), and publishes with
    /// [`build`](PublishBuilder::build) and its siblings. The returned
    /// [`Publication`](crate::Publication) keeps the broadcast published while it lives.
    ///
    /// A link sees a path through a grant prefix, which covers every path
    /// beneath it. A publication beneath another with a narrower audience
    /// therefore hides the upper one from every link outside its own
    /// audience, media relays included when the lower one is
    /// [`Audience::Peers`](crate::Audience::Peers). The node logs a warning when that happens.
    /// Publish a private broadcast beside a public one, not beneath it.
    /// moq's limits on a grant bound how many publications one peer can see,
    /// as [`moq_ext_access::visible_paths`] describes.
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

    /// Publishes at exactly `path`, such as a shared space that a token grants.
    ///
    /// The path names no publisher, so the builder's
    /// [`paths`](PublishBuilder::paths) does nothing here. Otherwise it is [`publish`](Self::publish).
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

    /// Returns the ticket of `peer`'s broadcast `name` under this node's convention.
    ///
    /// Does not check that anything is published there. For this node's own
    /// broadcast, [`Publication::ticket`](crate::Publication::ticket) returns the same.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] for a name that is empty or holds a
    /// `/`, and if the convention makes no path of it.
    pub fn ticket_for(&self, peer: EndpointId, name: &str) -> Result<BroadcastTicket, Error> {
        crate::publish::check_name(name)?;
        let path = self.shared.paths.path_for(peer, name)?;
        Ok(BroadcastTicket::at(peer, path))
    }

    /// Returns the convention that names this node's broadcasts.
    ///
    /// See [`NodeConfig::paths`]. As a [`PathOwnership`] rule it also names
    /// the peer a path of the convention belongs to.
    #[must_use]
    pub fn paths(&self) -> &dyn NodePaths {
        &*self.shared.paths
    }

    /// Returns the paths this node publishes, as they change.
    ///
    /// For a service that follows the publications of others in the same
    /// process, such as one that lists them.
    #[must_use]
    pub fn publications(&self) -> n0_watcher::Direct<BTreeSet<Path>> {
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

    /// Resolves `path` in the route table.
    ///
    /// If no route exists yet, reaches out as `reach` says. Cancellation safe:
    /// a dial this call started continues for other callers.
    ///
    /// The [crate docs](crate#trust-and-grants) explain the trust model.
    ///
    /// # Errors
    ///
    /// Fails with:
    ///
    /// - [`Error::Moq`] or [`Error::InvalidPath`] for a path that cannot be
    ///   published, as [`publish`](Self::publish) does.
    /// - [`Error::NoRoute`] if `reach` allows no way to reach the path.
    /// - [`Error::Transport`] if the publisher cannot be dialed and no media relay can
    ///   stand in.
    /// - [`Error::NotGranted`] if the publisher's grant does not let it
    ///   publish the path and no media relay can stand in.
    /// - [`Error::Refused`] if the publisher refuses the session and no media
    ///   relay can stand in.
    /// - [`Error::NotAnnounced`] if the publisher's session ends before it
    ///   announces the path.
    /// - [`Error::Unresolved`] if the route table refuses the path.
    /// - [`Error::ShutDown`] once the node has shut down.
    pub async fn subscribe(
        &self,
        path: impl TryInto<Path, Error: Into<moq_net::Error>>,
        reach: Reach,
    ) -> Result<Subscription, Error> {
        route::subscribe(self, crate::error::to_path(path)?, reach).await
    }

    /// Resolves the broadcast `ticket` names, whatever grants this node has.
    ///
    /// The node first claims the path for the ticket's peer with
    /// [`claim_path`](Self::claim_path), and the subscription holds the claim
    /// for as long as it lives. Then this is [`subscribe`](Self::subscribe)
    /// with [`Reach::Both`]. When the last subscription of a path drops, the
    /// grant narrows again, and moq ends what local readers read there.
    ///
    /// A ticket that names a [relay](BroadcastTicket::relay) is read from
    /// that media relay only, and claims nothing, but its peer must still own
    /// its path, as for [`claim_path`](Self::claim_path). The node attaches a
    /// receive-only link to it that presents the ticket's
    /// [token](BroadcastTicket::token), offers the relay none of this node's
    /// publications, and brings in only the ticket's broadcast, into an
    /// [origin](Subscription::origin) of the subscription's own rather than
    /// the route table. The subscription ends once that relay no longer
    /// serves the broadcast, and detaches the link when it drops. The relay
    /// serves the broadcast at the ticket's string without relay and token,
    /// which is then the subscription's [path](Subscription::path).
    ///
    /// Nothing signs a broadcast end to end, so the relay a ticket names
    /// decides what the viewer sees at the ticket's path, and it learns this
    /// node's endpoint id. Such a ticket is only as trustworthy as that relay
    /// and whoever sent the ticket. To read from the publisher instead, pass
    /// `BroadcastTicket::at(ticket.peer(), ticket.path().clone())`, which
    /// drops the relay and the token.
    ///
    /// A ticket without a relay that carries a token presents it to the
    /// publisher on a session of the subscription's own, unless the route
    /// table already serves the path. That session brings the publisher's
    /// announcements into an [origin](Subscription::origin) of the
    /// subscription rather than the route table, offers the publisher none of
    /// this node's publications, and closes when the subscription drops. A
    /// ticket comes from whoever shared it, so its token never changes what
    /// this node's other sessions with the publisher may do, and no
    /// [`connect`](Self::connect) returns that session. A publisher that wants
    /// no token ignores it.
    ///
    /// # Errors
    ///
    /// As [`claim_path`](Self::claim_path), and as [`subscribe`](Self::subscribe).
    /// Through a relay, fails with [`Error::NotOwner`] if the ticket's peer
    /// does not own its path, with [`Error::RelayRefused`] if the relay
    /// refuses the token, or a viewer without one, and with
    /// [`Error::RelayUnreachable`] if its first dial fails. Once the relay
    /// admitted the viewer, this waits until the relay serves the broadcast,
    /// which a relay that neither pulls the ticket nor has it pushed never
    /// does: bound the wait with a timeout. Without a relay, fails
    /// with [`Error::Refused`] if the publisher refuses the session.
    pub async fn subscribe_ticket(&self, ticket: &BroadcastTicket) -> Result<Subscription, Error> {
        route::subscribe_ticket(self, ticket).await
    }

    /// Returns the route table.
    ///
    /// It holds what [`subscribe`](Self::subscribe) resolves in, and its
    /// [`announced`](origin::Consumer::announced) stream lists the paths.
    #[must_use]
    pub fn origin(&self) -> origin::Consumer {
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
        self.connect_with(peer, ConnectOptions::default()).await
    }

    /// Dials `peer` with a token, a path, a cost, or iroh's connect options.
    ///
    /// An existing session with the peer, or a dial in flight to it with the
    /// same token, is returned as it is, and the other options go unused. A
    /// session presents only the token it opened with, so a token no existing
    /// session presented dials a new session. Once the peer accepted that
    /// token, the new session announces for the peer and replaces the
    /// sessions this node dialed without a token or with another one, so an
    /// application renews its token by connecting with the new one before
    /// the old one expires. Sessions the peer opened stay open. A peer that
    /// refuses the token leaves the existing sessions as they were. The session a ticket's token opened for
    /// [`subscribe_ticket`](Self::subscribe_ticket) is never returned here,
    /// and its token conflicts with none.
    ///
    /// With [`ConnectOptions::forwarder`], the session is a forwarder session,
    /// separate from the plain session that [`connect`](Self::connect)
    /// returns.
    ///
    /// # Errors
    ///
    /// As [`connect`](Self::connect). Fails with [`Error::TokenConflict`]
    /// while a dial to the peer with another token is in flight, since the
    /// two would replace each other.
    pub async fn connect_with(
        &self,
        peer: impl Into<EndpointAddr>,
        options: ConnectOptions,
    ) -> Result<Session, Error> {
        if self.shared.shutdown.is_cancelled() {
            return Err(e!(Error::ShutDown));
        }
        let (reply, reply_rx) = oneshot::channel();
        self.shared
            .actor
            .send(ActorMessage::Connect {
                peer: peer.into(),
                options,
                reply,
            })
            .await
            .map_err(|_| e!(Error::ShutDown))?;
        reply_rx.await.map_err(|_| e!(Error::ShutDown))?
    }

    /// Dials a session of one ticket subscription's own, whose peer's announcements enter `origin`.
    ///
    /// No other connect shares the dial or gets the session, and its token
    /// leaves the other sessions with the peer as they are.
    pub(crate) async fn connect_ticket(
        &self,
        peer: EndpointAddr,
        options: ConnectOptions,
        origin: origin::Producer,
    ) -> Result<Session, Error> {
        if self.shared.shutdown.is_cancelled() {
            return Err(e!(Error::ShutDown));
        }
        let (reply, reply_rx) = oneshot::channel();
        self.shared
            .actor
            .send(ActorMessage::ConnectTicket {
                peer,
                options,
                origin,
                reply,
            })
            .await
            .map_err(|_| e!(Error::ShutDown))?;
        reply_rx.await.map_err(|_| e!(Error::ShutDown))?
    }

    /// Creates the peer group whose paths lie under `root`, or returns the one that exists.
    ///
    /// Each member may read everything under the root and publish under
    /// `<root>/<its id>/`. [`PeerGroupOptions::with_open_paths`] lets members
    /// publish anywhere under the root. The peer group's
    /// [`audience`](PeerGroup::audience) admits the members. A call with the
    /// options of the peer group that exists returns it. Peer groups are
    /// experimental: see [`PeerGroup`].
    ///
    /// # Errors
    ///
    /// Fails with [`Error::PeerGroupOverlap`] when `root` covers or lies under
    /// another peer group's root, [`Error::PeerGroupExists`] when a peer group
    /// exists at `root` with other options, [`Error::ReservedPath`] for the
    /// empty root and a root that overlaps the node's own path convention,
    /// [`Error::NotPeerGroupAudience`] when a publication with another
    /// audience already exists under `root`, [`Error::InvalidPath`] or
    /// [`Error::Moq`] for a root that cannot be published, and
    /// [`Error::ShutDown`] once the node has shut down.
    pub fn peer_group(
        &self,
        root: impl TryInto<Path, Error: Into<moq_net::Error>>,
        options: PeerGroupOptions,
    ) -> Result<PeerGroup, Error> {
        crate::peer_group::create(self, crate::error::to_path(root)?, options)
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
        /// What the stream carries from one poll to the next.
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

    /// Attaches to the media relay at `config.url`, redialing it with backoff.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidRelayUrl`] for an unsupported URL scheme or
    /// an `iroh://` URL without an endpoint id, [`Error::Relay`] if the client
    /// cannot be set up, and [`Error::ShutDown`] once the node has shut down.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn attach_relay(&self, config: RelayConfig) -> Result<RelayLink, Error> {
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
    use moq_net::{Path, Prefix, Prefixes};
    use n0_tracing_test::traced_test;

    use super::*;
    use crate::{SessionRequest, policy::PeerRequest};

    /// Puts a peer's broadcasts at `stage/<peer>/<name>`.
    #[derive(Debug, Clone)]
    struct StagePaths;

    impl PathConvention for StagePaths {
        fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
            Ok(format!("stage/{publisher}/{name}").try_into()?)
        }
    }

    impl PathOwnership<EndpointId> for StagePaths {
        fn domain(&self) -> Prefixes {
            Prefixes::from("stage".parse::<Prefix>().expect("a prefix"))
        }

        fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
            let prefix: Prefix = format!("stage/{peer}").parse().expect("a prefix");
            Prefixes::from(prefix)
        }

        fn owner_of(&self, path: &str) -> Option<EndpointId> {
            let (peer, name) = path.strip_prefix("stage/")?.split_once('/')?;
            let id: EndpointId = peer.parse().ok()?;
            (id.to_string() == peer && !name.is_empty()).then_some(id)
        }
    }

    /// A rule in which `0` owns every path under `shared/`, whatever ids those paths hold.
    #[derive(Debug)]
    struct SharedBy(EndpointId);

    impl PathOwnership<EndpointId> for SharedBy {
        fn domain(&self) -> Prefixes {
            Prefixes::from("shared".parse::<Prefix>().expect("a prefix"))
        }

        fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
            match *peer == self.0 {
                true => Prefixes::from("shared".parse::<Prefix>().expect("a prefix")),
                false => Prefixes::new(),
            }
        }

        fn owner_of(&self, path: &str) -> Option<EndpointId> {
            path.starts_with("shared/").then_some(self.0)
        }
    }

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    fn path(text: &str) -> Path {
        Path::new(text).expect("a path")
    }

    /// Returns the grant `node`'s policy gives `peer` when it connects.
    fn decided(node: &Node, peer: EndpointId) -> Option<Grant> {
        let request = PeerRequest::new(peer, SessionRequest::default(), policy::Event::Connect);
        n0_future::future::block_on(DynPolicy::decide(&*node.shared.policy, &request))
            .ok()
            .map(|authorization| authorization.grant)
    }

    async fn spawn_node(config: NodeConfig) -> Node {
        Node::new(crate::test_util::endpoint().await, config)
    }

    #[test]
    fn the_default_convention_is_live_paths() {
        let peer = id();
        let path = NodeConfig::default()
            .paths
            .path_for(peer, "cam")
            .expect("a path");
        assert_eq!(path.as_str(), format!("live/{peer}/cam"));
    }

    /// The convention set with `with_paths` decides the claims, and the live paths no longer do.
    #[tokio::test]
    async fn with_paths_moves_the_claim_rule() {
        let node = spawn_node(NodeConfig::default().with_paths(StagePaths)).await;
        let (peer, other) = (id(), id());
        let own = path(&format!("stage/{peer}/cam"));
        node.claim_path(peer, &own).expect("its own stage path");
        let err = node
            .claim_path(other, &own)
            .expect_err("another peer's stage path");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
        assert_eq!(node.shared.ownership.owner_of(own.as_str()), Some(peer));
        assert_eq!(
            node.shared.ownership.owner_of(&format!("live/{peer}/cam")),
            None,
            "the live paths are not the convention"
        );
        node.shutdown().await;
    }

    #[tokio::test]
    async fn an_added_rule_joins_the_convention_in_any_order() {
        let alice = id();
        let configs = [
            NodeConfig::default()
                .with_paths(StagePaths)
                .with_path_ownership(SharedBy(alice)),
            NodeConfig::default()
                .with_path_ownership(SharedBy(alice))
                .with_paths(StagePaths),
        ];
        let peer = id();
        for config in configs {
            let node = spawn_node(config).await;
            let ownership = &node.shared.ownership;
            assert_eq!(ownership.owner_of(&format!("stage/{peer}/cam")), Some(peer));
            assert_eq!(ownership.owner_of("shared/cam"), Some(alice));
            node.shutdown().await;
        }
    }

    #[tokio::test]
    async fn publish_own_paths_opens_the_union_and_nothing_else() {
        let alice = id();
        let config = NodeConfig::default()
            .with_paths(StagePaths)
            .with_path_ownership(SharedBy(alice))
            .with_publish_own_paths();
        let node = spawn_node(config).await;
        let (peer, other) = (id(), id());

        let grant = decided(&node, peer).expect("admitted");
        assert!(grant.allows_publish(&format!("stage/{peer}/cam")));
        assert!(!grant.allows_publish(&format!("stage/{other}/cam")));
        assert!(!grant.allows_publish(&format!("live/{peer}/cam")));
        assert!(!grant.allows_publish("shared/cam"));
        assert!(grant.allows_subscribe("anything"));
        let grant = decided(&node, alice).expect("admitted");
        assert!(grant.allows_publish("shared/cam"));
        node.shutdown().await;

        let closed = spawn_node(NodeConfig::default()).await;
        let grant = decided(&closed, peer).expect("admitted");
        assert!(!grant.allows_publish(&format!("live/{peer}/cam")));
        closed.shutdown().await;
    }

    #[tokio::test]
    #[traced_test]
    async fn an_explicit_policy_wins_over_publish_own_paths() {
        let config = NodeConfig::default()
            .with_publish_own_paths()
            .with_policy(policy::Open(Grant::nothing()));
        let node = spawn_node(config).await;
        let peer = id();
        let grant = decided(&node, peer).expect("admitted");
        assert!(!grant.allows_publish(&format!("live/{peer}/cam")));
        assert!(logs_contain("with_publish_own_paths"));
        node.shutdown().await;
    }

    /// Inside a rule's domain the rules decide, and outside every domain the generic rule.
    #[tokio::test]
    async fn a_rules_domain_decides_where_the_generic_rule_applies() {
        let (alice, bob) = (id(), id());
        let node = spawn_node(NodeConfig::default().with_path_ownership(SharedBy(alice))).await;

        let shared = path(&format!("shared/{bob}/cam"));
        let err = node
            .claim_path(bob, &shared)
            .expect_err("the rule names alice, though a segment is bob's id");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
        node.claim_path(alice, &shared).expect("alice owns it");

        let live = path(&format!("live/{bob}/cam"));
        node.claim_path(bob, &live)
            .expect("the live paths name bob");

        for inside in [format!("live/{bob}"), format!("live/x/{bob}/cam")] {
            let err = node
                .claim_path(bob, &path(&inside))
                .expect_err("inside the live domain, the live paths name no owner");
            assert!(matches!(err, Error::NotOwner { .. }), "{inside}: {err:#}");
        }

        let uncovered = path(&format!("other/{bob}/cam"));
        node.claim_path(bob, &uncovered)
            .expect("outside every domain, one segment is bob's id");
        let err = node
            .claim_path(alice, &uncovered)
            .expect_err("the generic rule names bob");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
        node.shutdown().await;
    }
}
