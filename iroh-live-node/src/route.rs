//! The route table, and the subscriptions that resolve paths in it.
//!
//! Every link announces straight into the node's route table. A session's
//! subscriber is the table tagged [`Link::Peer`](origin::Link::Peer), gated by the session's
//! authorization. A media relay's subscriber is the table tagged [`Link::Upstream`](origin::Link::Upstream).
//! Every link serves the table's local view, which hides both, so no route
//! learned on one link is offered on another. Which link a route came from is
//! the node id its route reports,
//! [`RouteInfo::peer_node`](origin::RouteInfo::peer_node).

use std::{
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use moq_net::{
    NodeId, Path, Prefix, Prefixes, broadcast,
    origin::{self, RouteEvent, RouteKind},
};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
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

/// How long [`served_over`] waits on a probe, and between probes while a route covers the path.
const REPROBE_PAUSE: Duration = Duration::from_secs(1);

/// A path resolved in a route table.
///
/// moq moves the broadcast between routes of one identity without ending it.
/// When another identity takes the path over, [`broadcast`](Self::broadcast)
/// switches to what serves it now. moq-lite-07 carries the publisher's identity
/// across media relays, so a move between a direct link and a media relay keeps
/// the broadcast. Cheap to clone. For media, `iroh_live::media::SubscriptionExt::remote_broadcast` reads it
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
    /// Cancelled once nothing serves the path.
    ended: CancellationToken,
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
    /// `pin` is the link whose session `broadcast` was read from directly: such
    /// a subscription never moves and ends with the broadcast, which ends with
    /// the session. Without a pin it follows the table. Must run inside a tokio
    /// runtime.
    pub(crate) fn new(
        path: Path,
        origin: origin::Consumer,
        broadcast: broadcast::Consumer,
        pin: Option<LinkId>,
        shared: Weak<Shared>,
    ) -> Self {
        let routes = Routes::new(&origin, &path);
        let current = watch::Sender::new(broadcast.clone());
        let ended = CancellationToken::new();
        let follow = match pin {
            Some(_) => {
                let ended = ended.clone();
                tokio::spawn(async move {
                    let _ended = ended.drop_guard();
                    broadcast.closed().await;
                })
            }
            None => tokio::spawn(follow(
                path.clone(),
                origin.clone(),
                current.clone(),
                ended.clone(),
            )),
        };
        Self {
            inner: Arc::new(SubscriptionInner {
                path,
                origin,
                current,
                ended,
                _follow: AbortOnDropHandle::new(follow),
                pin,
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
    /// The publisher writes it with [`PublishBuilder::build_value`](crate::PublishBuilder::build_value) or a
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

    /// Waits until nothing serves the path.
    ///
    /// A subscription from [`Session::subscribe`] never moves, and ends with
    /// its session. Cancellation safe.
    pub async fn closed(&self) {
        self.inner.ended.cancelled().await;
    }
}

/// Follows `path` in `origin` and keeps `current` on what serves it, until nothing does.
///
/// moq moves between routes of one identity by itself, and hands out each
/// identity that takes the path over. Once the broadcast ends, this asks the
/// table again after [`REASK_PAUSE`], and ends if no route serves the path.
async fn follow(
    path: Path,
    origin: origin::Consumer,
    current: watch::Sender<broadcast::Consumer>,
    ended: CancellationToken,
) {
    let _ended = ended.drop_guard();
    let mut following = origin.follow(&path, None).ok();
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
                    debug!(%path, "another identity serves the path");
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
            _ = serving.closed() => {}
        }
        tokio::time::sleep(REASK_PAUSE).await;
        match origin.request(&path, None).await {
            Ok(next) if !next.is_closed() => {
                debug!(%path, "broadcast ended, a route still serves it");
                current.send_replace(next);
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

/// Waits until `session`'s peer serves `path`, and returns the broadcast read over the session.
///
/// A route at the path in `view` is only a hint, since any link granted the
/// path can announce it. Only a track listing the peer answers over the
/// session shows that the peer serves it. Until then this probes again on
/// each route change at the path, and every [`REPROBE_PAUSE`] while a route
/// covers it: a better-ranked route can hide the peer's own. Fails with
/// [`moq_net::Error::Closed`] once the route table closes.
pub(crate) async fn served_over(
    session: &moq_net::Session,
    view: &origin::Consumer,
    path: &Path,
) -> Result<broadcast::Consumer, moq_net::Error> {
    let mut routes = routes_under(view, path)?;
    let mut covered = false;
    loop {
        tokio::select! {
            event = routes.next() => {
                let event = event.ok_or(moq_net::Error::Closed)?;
                if event.announce.prefix != *path {
                    continue;
                }
                covered = live_route(&event).is_some();
                if !covered {
                    continue;
                }
            }
            _ = tokio::time::sleep(REPROBE_PAUSE), if covered => {}
        }
        let broadcast = session.consume_broadcast(path.clone())?;
        if peer_serves(&broadcast).await? {
            return Ok(broadcast);
        }
        debug!(%path, "a route covers the path, but the session's peer does not serve it yet");
    }
}

/// Reports whether the peer behind `broadcast` answers its track listing.
///
/// A refusal or no answer within [`REPROBE_PAUSE`] reads as not served, and a
/// peer that cannot list tracks as serving it.
async fn peer_serves(broadcast: &broadcast::Consumer) -> Result<bool, moq_net::Error> {
    let mut tracks = broadcast.tracks()?;
    match tokio::time::timeout(REPROBE_PAUSE, tracks.next()).await {
        Ok(Ok(Some(_))) => Ok(true),
        Ok(Ok(None)) | Err(_) => Ok(false),
        // The peer does not publish the path, or does not serve it to this
        // node under the current grants, which a reauthorize may change.
        Ok(Err(moq_net::Error::Stream(
            moq_net::StreamError::NotFound | moq_net::StreamError::Unauthorized,
        ))) => Ok(false),
        // A peer that cannot list the broadcast, such as a media relay whose
        // copy comes from a moq-lite-06 publisher, gives no signal: the route
        // is all there is to go on, and reads still go to the peer alone.
        Ok(Err(moq_net::Error::Stream(moq_net::StreamError::NotSupported))) => Ok(true),
        Ok(Err(err)) => Err(err),
    }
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
pub(crate) async fn subscribe(
    node: &Node,
    path: Path,
    reach: Reach,
) -> Result<Subscription, Error> {
    check_path(&path)?;
    if node.shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    // Under a peer group's root a member's broadcast comes from the member
    // alone, never from a route another peer or a media relay announced at
    // its path.
    if node
        .shared
        .state
        .lock()
        .expect("poisoned")
        .peer_group_at(&path)
        .is_some()
    {
        return match reach {
            Reach::Direct(peer) | Reach::Both(peer) if peer != node.shared.id => {
                node.connect(peer).await?.subscribe(&path).await
            }
            // This node's own publication, or nothing.
            _ => {
                let local = node.shared.table.consume().local();
                match local.request(&path, None).await {
                    Ok(broadcast) => Ok(subscription(&node.shared, path, local, broadcast)),
                    Err(_) => Err(e!(Error::NoRoute { path })),
                }
            }
        };
    }
    let table = node.shared.table.consume();
    // A route the table already knows answers at once.
    if let Ok(broadcast) = table.request(&path, None).await {
        debug!(%path, "resolved through an existing route");
        return Ok(subscription(&node.shared, path, table, broadcast));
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
        return outcome(&node.shared, path, table, resolved);
    };

    debug!(%path, peer = %peer.fmt_short(), relays, "dialing the publisher");
    let routed = {
        let (table, path) = (table.clone(), path.clone());
        async move { routed(&table, &path).await }
    };
    tokio::pin!(routed);
    let connected = tokio::select! {
        resolved = &mut routed => return outcome(&node.shared, path, table, resolved),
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
                resolved = &mut routed => return outcome(&node.shared, path, table, resolved),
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
    outcome(&node.shared, path, table, resolved)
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
) -> Result<Subscription, Error> {
    match resolved {
        Ok(broadcast) => Ok(subscription(shared, path, table, broadcast)),
        Err(moq_net::Error::Closed) => Err(e!(Error::ShutDown)),
        Err(source) => Err(e!(Error::Unresolved { path, source })),
    }
}

/// Returns a subscription to `path` that follows the route table.
fn subscription(
    shared: &Arc<Shared>,
    path: Path,
    table: origin::Consumer,
    broadcast: broadcast::Consumer,
) -> Subscription {
    Subscription::new(path, table, broadcast, None, Arc::downgrade(shared))
}

#[cfg(test)]
mod tests {
    use moq_net::{Identity, origin::RouteOptions};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// A follow task over a local route table, and the broadcast it keeps current.
    struct Followed {
        current: watch::Sender<broadcast::Consumer>,
        ended: CancellationToken,
        _task: AbortOnDropHandle<()>,
    }

    impl Followed {
        /// Resolves `path` in `table` and follows it.
        async fn start(table: &origin::Producer, path: &str) -> Self {
            let path = Path::new(path).expect("a path");
            let consumer = table.consume();
            let broadcast = tokio::time::timeout(TIMEOUT, consumer.request(&path, None))
                .await
                .expect("resolved in time")
                .expect("a route serves the path");
            let current = watch::Sender::new(broadcast);
            let ended = CancellationToken::new();
            let task = tokio::spawn(follow(path, consumer, current.clone(), ended.clone()));
            Self {
                current,
                ended,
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
        let followed = Followed::start(&table, "cam").await;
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
        let followed = Followed::start(&table, "cam").await;
        assert_eq!(followed.identity(), Some(first.identity()));

        drop(first);
        followed.moves_to(&second.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test]
    async fn a_successor_that_routes_just_after_the_end_takes_over() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam").await;
        // Long enough that the end is not a quick one.
        tokio::time::sleep(Duration::from_millis(1100)).await;

        drop(first);
        tokio::time::sleep(REASK_PAUSE / 4).await;
        let second = route(&table, "cam", 1);
        followed.moves_to(&second.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test]
    async fn the_subscription_ends_once_nothing_serves_the_path() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let only = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam").await;

        drop(only);
        followed.ends().await;
    }
}
