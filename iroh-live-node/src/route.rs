//! The route table, and the subscriptions that resolve paths in it.
//!
//! Every link announces straight into the node's route table. A session's
//! subscriber is the table tagged [`Link::Peer`], gated by the session's
//! authorization. A media relay's subscriber is the table tagged [`Link::Upstream`].
//! Every link serves the table's local view, which hides both, so no route
//! learned on one link is offered on another. Which link a route came from is
//! the node id its route reports,
//! [`RouteInfo::peer_node`](origin::RouteInfo::peer_node).

use std::{
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use moq_net::{
    Identity, NodeId, Path, Prefix, Prefixes, broadcast,
    origin::{self, Link, RouteEvent, RouteKind},
};
use n0_error::e;
use n0_future::{Stream, task::AbortOnDropHandle};
use serde::de::DeserializeOwned;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span};

use crate::{
    BroadcastTicket, Error, LinkId, Node, PathClaim, Reach, ServingLink, Session, ValueReader,
    node::Shared,
    publish::check_path,
    state::{LinkEntry, State},
};

/// The pause before asking the table again once a broadcast ended.
///
/// A successor, such as a second session with the publisher that may
/// announce only once the first ends, needs a moment to enter the table.
const REASK_PAUSE: Duration = Duration::from_millis(100);

/// A path resolved in a route table.
///
/// moq moves the broadcast between routes of one identity without ending it.
/// When another identity takes the path over, [`broadcast`](Self::broadcast)
/// switches to what serves it now. moq-lite-06 names no identity on the wire,
/// so each of its sessions mints its own: there a move between a direct link and a
/// media relay is such a switch, and readers of the old broadcast start over on the new. Cheap
/// to clone. For media, `iroh_live::media::SubscriptionExt::remote_broadcast` reads it
/// as a `RemoteBroadcast` that adapts to the serving link.
///
/// # Examples
///
/// ```no_run
/// # async fn run(node: iroh_live_node::Node, peer: iroh::EndpointId)
/// # -> Result<(), iroh_live_node::Error> {
/// use iroh_live_node::Reach;
///
/// let subscription = node.subscribe("live/camera", Reach::Both(peer)).await?;
/// let broadcast = subscription.broadcast();
/// # drop(broadcast);
/// // Resolves once no route serves the path any more.
/// subscription.closed().await;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, derive_more::Debug)]
#[debug("Subscription({}, pinned {})", inner.path, inner.pin.is_some())]
pub struct Subscription {
    inner: Arc<SubscriptionInner>,
}

/// What every clone of a [`Subscription`] shares.
struct SubscriptionInner {
    path: Path,
    origin: origin::Consumer,
    /// The broadcast [`Subscription::broadcast`] returns, which the follow task updates.
    current: watch::Sender<broadcast::Consumer>,
    /// Cancelled once nothing serves the path, or with the route table.
    ended: CancellationToken,
    /// Whether the follow task waits for a new route once nothing serves the path.
    keep_open: bool,
    /// Follows the path for as long as the subscription lives.
    _follow: AbortOnDropHandle<()>,
    /// The link the subscription reads from, if it does not follow the whole table.
    pin: Option<LinkId>,
    /// The route serving the path, as the table announces it.
    routes: Mutex<Routes>,
    shared: Weak<Shared>,
    /// The ticket claim that lets the publisher announce the path, while held.
    claim: OnceLock<PathClaim>,
}

/// The route that serves one path, as the route table announces it.
struct Routes {
    path: Path,
    announced: Option<origin::Routes>,
    hop: Option<NodeId>,
}

impl Routes {
    /// Starts following the routes at exactly `path` in `table`.
    fn new(table: &origin::Consumer, path: &Path) -> Self {
        let announced = routes_under(table, path).ok();
        Self {
            path: path.clone(),
            announced,
            hop: None,
        }
    }

    /// Returns the hop of the link the route serving the path entered through.
    fn hop(&mut self) -> Option<NodeId> {
        let announced = self.announced.as_mut()?;
        while let Some(event) = announced.try_next() {
            if event.announce.prefix == self.path {
                self.hop = live_route(&event).and_then(|announce| announce.route.peer_node());
            }
        }
        self.hop
    }
}

/// Creates a route table and spawns its driver, which stops when the handle drops.
///
/// # Panics
///
/// Panics when called outside a Tokio runtime.
pub(crate) fn spawn_table(config: origin::Config) -> (origin::Producer, AbortOnDropHandle<()>) {
    let (table, driver) = origin::Producer::new(config);
    let task = tokio::spawn(
        async move {
            let err = moq_net::clock::run(driver).await;
            debug!(error = %err, "route table finished");
        }
        .instrument(info_span!("route_table")),
    );
    (table, AbortOnDropHandle::new(task))
}

/// Returns the routes `table` announces at `path` and beneath it.
///
/// A scope is a set of prefixes, so a caller after the route at exactly
/// `path` skips the events of paths beneath it.
fn routes_under(table: &origin::Consumer, path: &Path) -> Result<origin::Routes, moq_net::Error> {
    let prefix = path
        .as_str()
        .parse::<Prefix>()
        .map_err(|_| moq_net::StreamError::Unauthorized)?;
    Ok(table.scope("", &Prefixes::from(prefix))?.routes())
}

impl Subscription {
    /// Creates a subscription that reads `broadcast`, resolved at `path` in `origin`.
    ///
    /// `pin` is the link, and the identity it announced, that the subscription
    /// is limited to. With `keep_open`, the subscription waits for a new
    /// route once nothing serves the path, unless it is pinned. Must run
    /// inside a tokio runtime.
    pub(crate) fn new(
        path: Path,
        origin: origin::Consumer,
        broadcast: broadcast::Consumer,
        pin: Option<(LinkId, Identity)>,
        keep_open: bool,
        shared: Weak<Shared>,
    ) -> Self {
        let routes = Routes::new(&origin, &path);
        let current = watch::Sender::new(broadcast);
        let ended = CancellationToken::new();
        let identity = pin.as_ref().map(|(_, identity)| identity.clone());
        let following = origin.follow(&path, identity.clone()).ok();
        // A pinned subscription closes with its identity, and one without a
        // stream of routes has nothing to wait on.
        let keep_open = keep_open && identity.is_none() && following.is_some();
        // A subscription made outside a node waits for its route table alone.
        let shutdown = shared
            .upgrade()
            .map(|shared| shared.shutdown.clone())
            .unwrap_or_default();
        let follow = tokio::spawn(follow(
            path.clone(),
            origin.clone(),
            identity,
            following,
            current.clone(),
            ended.clone(),
            keep_open,
            shutdown,
        ));
        Self {
            inner: Arc::new(SubscriptionInner {
                path,
                origin,
                current,
                ended,
                keep_open,
                _follow: AbortOnDropHandle::new(follow),
                pin: pin.map(|(link, _)| link),
                routes: Mutex::new(routes),
                shared,
                claim: OnceLock::new(),
            }),
        }
    }

    /// Keeps `claim` alive for as long as the subscription lives.
    fn holding(self, claim: PathClaim) -> Self {
        self.inner.claim.set(claim).ok();
        self
    }

    /// Returns the path this subscription resolves.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Returns the route table the path was resolved in.
    #[must_use]
    pub fn origin(&self) -> origin::Consumer {
        self.inner.origin.clone()
    }

    /// Returns the broadcast that serves the path now.
    ///
    /// A later call may return a newer broadcast than an earlier one. For
    /// media, `iroh_live::media::SubscriptionExt::remote_broadcast` reads it
    /// as a `RemoteBroadcast` that adapts to the serving link.
    #[must_use]
    pub fn broadcast(&self) -> broadcast::Consumer {
        self.inner.current.borrow().clone()
    }

    /// Returns a reader of the latest-value JSON track `name` of the broadcast.
    ///
    /// The publisher writes it with [`Node::publish_value`] or a
    /// [`ValueWriter`](crate::ValueWriter) of its own. Each value carries the
    /// time it was published in [`Timed::at`]. The reader skips to the newest
    /// value with [`latest`](ValueReader::latest), and a late reader gets the
    /// current value at once. The reader follows the subscription: when the
    /// publisher restarts, it reads the track of the new broadcast, and it
    /// ends only once the subscription closes. For a reader of one broadcast
    /// with other limits, pass [`broadcast`](Self::broadcast)`().track(name)`
    /// to [`json::snapshot::Consumer::new`] with a config of its own.
    ///
    /// [`Timed::at`]: crate::json::Timed::at
    /// [`json::snapshot::Consumer::new`]: crate::json::snapshot::Consumer::new
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Moq`] when the broadcast has ended, or when a local
    /// broadcast has no track `name`. A remote publisher answers for its
    /// tracks itself, so there a missing track fails the first read instead.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run(subscription: iroh_live_node::Subscription)
    /// # -> Result<(), Box<dyn std::error::Error>> {
    /// let mut latency = subscription.value_track::<u64>("latency")?;
    /// while let Some(newest) = latency.latest().await? {
    ///     println!("latency {} ms", newest.value);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn value_track<T: DeserializeOwned>(&self, name: &str) -> Result<ValueReader<T>, Error> {
        let reader = ValueReader::new(self.clone(), self.inner.current.subscribe(), name)
            .map_err(|source| e!(Error::Moq { source }))?;
        debug!(path = %self.inner.path, track = name, "reading value track");
        Ok(reader)
    }

    /// Returns the session serving the broadcast now, if a direct session does.
    ///
    /// The session gives the iroh connection with its paths
    /// ([`Session::connection`]) and the latest reading of the link
    /// ([`Session::sample`]). Asking the subscription each time, rather than
    /// keeping a session from an earlier dial, follows the subscription when
    /// another link takes over. `None` while a media relay serves the broadcast.
    #[must_use]
    pub fn session(&self) -> Option<Session> {
        let shared = self.inner.shared.upgrade()?;
        let (link, _) = self.serving(&shared.state.lock().expect("poisoned"))?;
        // Link ids are unique across sessions and relays, so a relay finds none.
        shared
            .sessions
            .get()
            .into_iter()
            .find(|session| session.inner.link == link)
    }

    /// Returns the link serving the broadcast now, and its latest reading.
    ///
    /// `None` before the table announces a route, for a publication of this
    /// node, and once the serving link is gone. Also `None` when a media relay
    /// serves the route and several media relays feed the table, since a media relay's
    /// route does not say which media relay it came from.
    ///
    /// For the iroh connection and its paths, use [`session`](Self::session).
    #[must_use]
    pub fn serving_link(&self) -> Option<ServingLink> {
        let shared = self.inner.shared.upgrade()?;
        let state = shared.state.lock().expect("poisoned");
        let (link, entry) = self.serving(&state)?;
        Some(ServingLink {
            id: link,
            kind: entry.kind(),
            sample: entry.latest_sample.get(),
        })
    }

    /// Returns the link serving the broadcast now: the pinned one, or the best route's.
    fn serving<'a>(&self, state: &'a State) -> Option<(LinkId, &'a LinkEntry)> {
        let link = match self.inner.pin {
            Some(link) => link,
            None => {
                let hop = self.inner.routes.lock().expect("poisoned").hop()?;
                state.link_with_hop(hop)?
            }
        };
        Some((link, state.links.get(&link)?))
    }

    /// Reports whether the subscription stays open while nothing serves the path.
    ///
    /// True for one from [`Node::subscribe_kept_open`] until it closes.
    #[must_use]
    pub fn keeps_open(&self) -> bool {
        self.inner.keep_open && !self.inner.ended.is_cancelled()
    }

    /// Returns the broadcasts that serve the path, the current one first.
    ///
    /// Yields the newest broadcast each time [`broadcast`](Self::broadcast)
    /// changes, so a broadcast replaced before the stream is polled is
    /// skipped. Ends once the subscription closes. The stream holds the
    /// subscription open while it lives.
    pub fn broadcasts(&self) -> impl Stream<Item = broadcast::Consumer> + Send + Unpin + 'static {
        let mut current = self.inner.current.subscribe();
        current.mark_changed();
        Box::pin(n0_future::stream::unfold(
            (current, self.clone()),
            |(mut current, subscription)| async move {
                tokio::select! {
                    biased;
                    () = subscription.closed() => return None,
                    // The sender lives in the subscription, so this never fails.
                    changed = current.changed() => changed.ok()?,
                }
                let next = current.borrow_and_update().clone();
                Some((next, (current, subscription)))
            },
        ))
    }

    /// Waits until nothing serves the path.
    ///
    /// A pinned subscription never moves to another identity, and ends once
    /// its own no longer serves the path. One that
    /// [keeps open](Self::keeps_open) ends once the node shuts down.
    /// Cancellation safe.
    pub async fn closed(&self) {
        self.inner.ended.cancelled().await;
    }
}

/// Follows `path` in `origin` and keeps `current` on what serves it, until nothing does.
///
/// moq moves between routes of one identity by itself, and hands out each
/// identity that takes the path over. Once the broadcast ends, this asks the
/// table again after [`REASK_PAUSE`], and ends if no route serves the path,
/// unless `keep_open` is set: then it waits for the next route, until
/// `shutdown` is cancelled. With `identity` set, it follows only that
/// identity, and ends with it. `following` is `origin`'s stream of what
/// serves the path, which the task needs to keep open.
#[expect(
    clippy::too_many_arguments,
    reason = "the task's state, moved in once at its spawn"
)]
async fn follow(
    path: Path,
    origin: origin::Consumer,
    identity: Option<Identity>,
    mut following: Option<origin::Following>,
    current: watch::Sender<broadcast::Consumer>,
    ended: CancellationToken,
    keep_open: bool,
    shutdown: CancellationToken,
) {
    let _ended = ended.drop_guard();
    // Set while nothing serves the path, so the ended broadcast is not waited on again.
    let mut offline = false;
    loop {
        let serving = current.borrow().clone();
        let taken = async {
            match following.as_mut() {
                Some(following) => following.available().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            taken = taken => match taken {
                Ok(Some(next)) if !next.is_closed() => {
                    if offline {
                        info!(%path, "a route serves the path again");
                    } else {
                        debug!(%path, "another identity serves the path");
                    }
                    offline = false;
                    current.send_replace(next);
                    continue;
                }
                // The path went offline, or a takeover ended before it was
                // read. moq hands out what serves the path next.
                Ok(_) => continue,
                Err(moq_net::Error::Closed) => return,
                // A refusal: moq waits for the route to change.
                Err(_) => continue,
            },
            _ = serving.closed(), if !offline => {}
            () = shutdown.cancelled(), if offline => {
                debug!(%path, "the node shut down while nothing served the path");
                return;
            }
        }
        tokio::time::sleep(REASK_PAUSE).await;
        match origin.request(&path, identity.clone()).await {
            Ok(next) if !next.is_closed() => {
                debug!(%path, "broadcast ended, a route still serves it");
                current.send_replace(next);
            }
            _ if identity.is_none()
                && following.is_some()
                && keep_open
                && !shutdown.is_cancelled() =>
            {
                info!(%path, "nothing serves the path, waiting for a route");
                offline = true;
            }
            _ => return,
        }
    }
}

/// Resolves the broadcast `ticket` names, for [`Node::subscribe_ticket`].
pub(crate) async fn subscribe_ticket(
    node: &Node,
    ticket: &BroadcastTicket,
) -> Result<Subscription, Error> {
    let (peer, path) = (ticket.peer(), ticket.path());
    // A no-op for a path the node's grant policy already covers.
    let claim = node.claim_path(peer, path)?;
    let subscription = node.subscribe(path.clone(), Reach::Both(peer)).await?;
    Ok(subscription.holding(claim))
}

/// Returns the route table as direct sessions fill it, without media relays' routes.
pub(crate) fn direct_view(table: &origin::Producer) -> origin::Consumer {
    table.clone().with_link(Link::Upstream).consume()
}

/// Waits for a route to `path` that entered from a hop `from` accepts, and returns its identity.
pub(crate) async fn announced_by(
    view: &origin::Consumer,
    path: &Path,
    from: impl Fn(NodeId) -> bool,
) -> Result<Identity, moq_net::Error> {
    let mut announced = routes_under(view, path)?;
    while let Some(event) = announced.next().await {
        if event.announce.prefix == *path
            && let Some(announce) = live_route(&event)
            && announce.route.peer_node().is_some_and(&from)
        {
            return Ok(announce.route.identity().clone());
        }
    }
    Err(moq_net::Error::Closed)
}

/// Returns the route an event leaves covering the prefix, or `None` once no route does.
fn live_route(event: &RouteEvent) -> Option<&moq_net::announce::Announce> {
    match event.kind {
        RouteKind::Start | RouteKind::Update | RouteKind::Restart => Some(&event.announce),
        RouteKind::End | RouteKind::Offline => None,
        kind => {
            debug!(?kind, prefix = %event.announce.prefix, "unknown route kind, read as ended");
            None
        }
    }
}

/// Resolves `path` in the route table, for [`Node::subscribe`](crate::Node::subscribe).
///
/// With `keep_open`, the subscription waits through gaps, as
/// [`Node::subscribe_kept_open`](crate::Node::subscribe_kept_open) asks.
pub(crate) async fn subscribe(
    node: &Node,
    path: Path,
    reach: Reach,
    keep_open: bool,
) -> Result<Subscription, Error> {
    check_path(&path)?;
    if node.shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let table = node.shared.table.consume();
    // A route the table already knows answers at once.
    if let Ok(broadcast) = table.request(&path, None).await {
        debug!(%path, "resolved through an existing route");
        return Ok(subscription(
            &node.shared,
            path,
            table,
            broadcast,
            keep_open,
        ));
    }

    let (dial, relays) = match reach {
        Reach::Direct(peer) => (Some(peer), false),
        Reach::Relays => (None, true),
        Reach::Both(peer) => (Some(peer), true),
    };
    let relays = relays && node.shared.state.lock().expect("poisoned").has_relays();
    // This node's own publications are in the table already.
    let Some(peer) = dial.filter(|peer| *peer != node.shared.id) else {
        if !relays {
            return Err(e!(Error::NoRoute { path }));
        }
        debug!(%path, "waiting for a relay to route the path");
        let resolved = routed(&table, &path).await;
        return outcome(&node.shared, path, table, resolved, keep_open);
    };

    debug!(%path, peer = %peer.fmt_short(), relays, "dialing the publisher");
    let routed = {
        let (table, path) = (table.clone(), path.clone());
        async move { routed(&table, &path).await }
    };
    tokio::pin!(routed);
    let connected = tokio::select! {
        resolved = &mut routed => return outcome(&node.shared, path, table, resolved, keep_open),
        connected = node.connect(peer) => connected,
    };
    match connected {
        // The peer's announcement of the path would never enter the table.
        Ok(session) if !session.grant().allows_publish(path.as_str()) => {
            if !relays {
                return Err(Error::not_granted(path, peer, &session.grant()));
            }
            info!(%path, "the publisher may not publish the path here, waiting for a relay");
        }
        Ok(session) => {
            // The session ending is the end of the wait unless a relay can
            // still bring the path.
            tokio::select! {
                resolved = &mut routed => return outcome(&node.shared, path, table, resolved, keep_open),
                _ = session.closed() => {}
            }
            if !relays {
                return Err(e!(Error::NotAnnounced { path }));
            }
        }
        Err(err) if relays => {
            info!(%path, error = %err, "publisher unreachable, waiting for a relay")
        }
        Err(err) => return Err(err),
    }
    let resolved = routed.await;
    outcome(&node.shared, path, table, resolved, keep_open)
}

/// Waits until a route serves `path`, and resolves it.
pub(crate) async fn routed(
    table: &origin::Consumer,
    path: &Path,
) -> Result<broadcast::Consumer, moq_net::Error> {
    table
        .follow(path, None)?
        .available()
        .await?
        .ok_or(moq_net::Error::Closed)
}

/// Returns the subscription `resolved` makes, or why there is none.
fn outcome(
    shared: &Arc<Shared>,
    path: Path,
    table: origin::Consumer,
    resolved: Result<broadcast::Consumer, moq_net::Error>,
    keep_open: bool,
) -> Result<Subscription, Error> {
    match resolved {
        Ok(broadcast) => Ok(subscription(shared, path, table, broadcast, keep_open)),
        Err(moq_net::Error::Closed) => Err(e!(Error::ShutDown)),
        Err(source) => Err(e!(Error::Unresolved { path, source })),
    }
}

/// Returns a subscription to `path` that follows the route table, and waits through gaps with `keep_open`.
fn subscription(
    shared: &Arc<Shared>,
    path: Path,
    table: origin::Consumer,
    broadcast: broadcast::Consumer,
    keep_open: bool,
) -> Subscription {
    let shared = Arc::downgrade(shared);
    Subscription::new(path, table, broadcast, None, keep_open, shared)
}

#[cfg(test)]
mod tests {
    use moq_net::origin::RouteOptions;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// A follow task over a local route table, and the broadcast it keeps current.
    struct Followed {
        current: watch::Sender<broadcast::Consumer>,
        ended: CancellationToken,
        shutdown: CancellationToken,
        _task: AbortOnDropHandle<()>,
    }

    impl Followed {
        /// Resolves `path` in `table` and follows it, pinned to `identity` if given, waiting through gaps with `keep_open`.
        async fn start(
            table: &origin::Producer,
            path: &str,
            identity: Option<Identity>,
            keep_open: bool,
        ) -> Self {
            let path = Path::new(path).expect("a path");
            let consumer = table.consume();
            let broadcast =
                tokio::time::timeout(TIMEOUT, consumer.request(&path, identity.clone()))
                    .await
                    .expect("resolved in time")
                    .expect("a route serves the path");
            let current = watch::Sender::new(broadcast);
            let ended = CancellationToken::new();
            let shutdown = CancellationToken::new();
            let following = consumer.follow(&path, identity.clone()).ok();
            let task = tokio::spawn(follow(
                path,
                consumer,
                identity,
                following,
                current.clone(),
                ended.clone(),
                keep_open,
                shutdown.clone(),
            ));
            Self {
                current,
                ended,
                shutdown,
                _task: AbortOnDropHandle::new(task),
            }
        }

        /// Returns the identity of the broadcast the follow task keeps current.
        fn identity(&self) -> Option<Identity> {
            self.current.borrow().info().identity.clone()
        }

        /// Waits until the current broadcast is one of `identity`.
        async fn moves_to(&self, identity: &Identity) {
            tokio::time::timeout(TIMEOUT, async {
                while self.identity().as_ref() != Some(identity) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the subscription moved in time");
        }

        /// Waits until the follow task reports that nothing serves the path.
        async fn ends(&self) {
            tokio::time::timeout(TIMEOUT, self.ended.cancelled())
                .await
                .expect("the subscription ended in time");
        }
    }

    /// Publishes a broadcast at `path` with `cost`, until the route drops.
    fn route(table: &origin::Producer, path: &str, cost: u64) -> origin::Route {
        table
            .route(path, RouteOptions::default().with_cost(cost))
            .expect("a route")
    }

    #[tokio::test]
    async fn a_cheaper_instance_taking_over_moves_the_subscription() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 5);
        let followed = Followed::start(&table, "cam", None, false).await;
        assert_eq!(followed.identity(), Some(first.identity()));

        let second = route(&table, "cam", 1);
        followed.moves_to(&second.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test]
    async fn an_ending_instance_hands_over_to_one_that_remains() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 1);
        let second = route(&table, "cam", 5);
        let followed = Followed::start(&table, "cam", None, false).await;
        assert_eq!(followed.identity(), Some(first.identity()));

        drop(first);
        followed.moves_to(&second.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test]
    async fn a_successor_that_routes_just_after_the_end_takes_over() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", None, false).await;
        // Long enough that the end is not a quick one.
        tokio::time::sleep(Duration::from_millis(1100)).await;

        drop(first);
        tokio::time::sleep(REASK_PAUSE / 4).await;
        let second = route(&table, "cam", 1);
        followed.moves_to(&second.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test]
    async fn broadcasts_yields_the_current_one_then_each_takeover_and_ends() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 5);
        let path = Path::new("cam").expect("a path");
        let consumer = table.consume();
        let broadcast = tokio::time::timeout(TIMEOUT, consumer.request(&path, None))
            .await
            .expect("resolved in time")
            .expect("a route serves the path");
        let subscription = Subscription::new(path, consumer, broadcast, None, false, Weak::new());
        let mut broadcasts = subscription.broadcasts();
        let next = async |broadcasts: &mut (dyn Stream<Item = broadcast::Consumer> + Unpin)| {
            tokio::time::timeout(TIMEOUT, n0_future::StreamExt::next(broadcasts))
                .await
                .expect("the stream yields in time")
                .and_then(|broadcast| broadcast.info().identity.clone())
        };

        assert_eq!(next(&mut broadcasts).await, Some(first.identity()));
        let second = route(&table, "cam", 1);
        assert_eq!(next(&mut broadcasts).await, Some(second.identity()));
        drop((first, second));
        assert_eq!(next(&mut broadcasts).await, None);
    }

    #[tokio::test]
    async fn the_subscription_ends_once_nothing_serves_the_path() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let only = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", None, false).await;

        drop(only);
        followed.ends().await;
    }

    #[tokio::test]
    async fn a_subscription_kept_open_waits_through_a_gap() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", None, true).await;

        drop(first);
        tokio::time::sleep(REASK_PAUSE * 5).await;
        assert!(!followed.ended.is_cancelled());
        let second = route(&table, "cam", 1);
        followed.moves_to(&second.identity()).await;
        drop(second);
        tokio::time::sleep(REASK_PAUSE * 5).await;
        let third = route(&table, "cam", 1);
        followed.moves_to(&third.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test]
    async fn a_subscription_kept_open_ends_with_the_node() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", None, true).await;

        drop(first);
        tokio::time::sleep(REASK_PAUSE * 3).await;
        assert!(!followed.ended.is_cancelled());
        followed.shutdown.cancel();
        followed.ends().await;
    }

    /// Returns a subscription to `path` in `table`, kept open as asked, pinned to `identity` if given.
    async fn subscription(
        table: &origin::Producer,
        path: &str,
        identity: Option<Identity>,
        keep_open: bool,
    ) -> Subscription {
        let path = Path::new(path).expect("a path");
        let consumer = table.consume();
        let broadcast = tokio::time::timeout(TIMEOUT, consumer.request(&path, identity.clone()))
            .await
            .expect("resolved in time")
            .expect("a route serves the path");
        Subscription::new(
            path,
            consumer,
            broadcast,
            identity.map(|identity| (LinkId(1), identity)),
            keep_open,
            Weak::new(),
        )
    }

    #[tokio::test]
    async fn keeps_open_reports_the_option_until_the_subscription_closes() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 1);

        let open = subscription(&table, "cam", None, true).await;
        assert!(open.keeps_open());
        let pinned = subscription(&table, "cam", Some(first.identity()), true).await;
        assert!(!pinned.keeps_open(), "a pinned subscription keeps open");
        let plain = subscription(&table, "cam", None, false).await;
        assert!(!plain.keeps_open());

        drop(first);
        tokio::time::timeout(TIMEOUT, plain.closed())
            .await
            .expect("the subscription ended in time");
        assert!(open.keeps_open(), "a kept-open one closed in the gap");
    }

    #[tokio::test]
    async fn a_pinned_subscription_kept_open_still_ends_with_its_instance() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", Some(first.identity()), true).await;

        drop(first);
        followed.ends().await;
    }

    #[tokio::test]
    async fn a_pinned_subscription_never_moves_to_another_instance() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 5);
        let followed = Followed::start(&table, "cam", Some(first.identity()), false).await;

        let _second = route(&table, "cam", 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(followed.identity(), Some(first.identity()));
        drop(first);
        followed.ends().await;
    }

    #[tokio::test]
    async fn a_pinned_subscription_stays_while_its_instance_serves() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", Some(first.identity()), false).await;

        let other = route(&table, "other", 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!followed.ended.is_cancelled());
        drop((first, other));
        followed.ends().await;
    }
}
