//! The route table, and the subscriptions that resolve paths in it.
//!
//! Every link announces straight into the node's route table. A session's
//! subscriber is the table tagged [`Link::Peer`], gated by the session's
//! authorization. A media relay's subscriber is the table tagged [`Link::Upstream`].
//! Every link serves the table's local view, which hides both, so no route
//! learned on one link is offered on another. Which link a route came from is
//! the route's [`Source`]. The exceptions are the media relay a ticket names
//! and the session a ticket's token opens with its publisher, which announce
//! into an origin of the ticket's subscription and are served nothing.

use std::{
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use moq_net::{
    Identity, Path, Prefix, Prefixes, broadcast,
    origin::{self, Link, RouteEvent, RouteKind},
};
use n0_error::e;
use n0_future::{Stream, task::AbortOnDropHandle};
use n0_watcher::Watcher;
use serde::de::DeserializeOwned;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::{
    BroadcastTicket, ConnectOptions, Error, LinkId, Node, PathClaim, Reach, RelayStatus,
    ServingLink, Session, ValueReader,
    handshake::{Hop, Source},
    node::Shared,
    publish::check_path,
    relay::{self, TicketLink},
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
/// so each session mints its own: a move between a direct link and a media relay is
/// such a switch, and readers of the old broadcast start over on the new. Cheap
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
    keep_open: Arc<AtomicBool>,
    /// Whether the follow task can wait for a new route: it follows every
    /// identity at the path, and has a stream of the routes to wait on.
    may_keep_open: bool,
    /// Follows the path for as long as the subscription lives.
    _follow: AbortOnDropHandle<()>,
    /// The link the subscription reads from, if it does not follow the whole table.
    pin: Option<LinkId>,
    /// The route serving the path, as the table announces it.
    routes: Mutex<Routes>,
    shared: Weak<Shared>,
    /// The ticket claim that lets the publisher announce the path, while held.
    claim: OnceLock<PathClaim>,
    /// The link to the media relay a ticket named, stopped with the subscription.
    ticket_link: OnceLock<TicketLink>,
    /// The session a ticket's token opened, closed with the subscription.
    ticket_session: OnceLock<TicketSession>,
}

/// An origin of one ticket subscription's own, which only the ticket's broadcast enters.
pub(crate) struct TicketOrigin {
    origin: origin::Producer,
    /// What the ticket's link writes to: the origin, scoped to the ticket's path.
    scoped: origin::Producer,
    _driver: AbortOnDropHandle<()>,
}

impl TicketOrigin {
    /// Creates an origin for the ticket subscription to `path` on the node `shared`.
    pub(crate) fn new(shared: &Shared, path: &Path) -> Result<Self, Error> {
        let prefix = path.as_str().parse::<Prefix>().map_err(|_| {
            e!(Error::InvalidPath {
                path: path.to_string()
            })
        })?;
        let (origin, driver) = origin::Producer::new(origin::Config::new(Hop::of(&shared.id).id()));
        let driver = tokio::spawn(async move {
            moq_net::time::run(driver).await;
        });
        let scoped = origin
            .scope("", &Prefixes::from(prefix))
            .map_err(|source| e!(Error::Moq { source }))?;
        Ok(Self {
            origin,
            scoped,
            _driver: AbortOnDropHandle::new(driver),
        })
    }

    /// Returns where the ticket's link writes what it announces.
    pub(crate) fn scoped(&self) -> origin::Producer {
        self.scoped.clone()
    }

    /// Returns the origin the ticket's broadcast enters.
    pub(crate) fn consume(&self) -> origin::Consumer {
        self.origin.consume()
    }
}

/// The session a ticket's token opened with the publisher, for that ticket's subscription alone.
///
/// Dropping it closes the session.
struct TicketSession {
    session: Session,
    origin: TicketOrigin,
}

impl Drop for TicketSession {
    fn drop(&mut self) {
        self.session.close(moq_net::Error::Cancel);
    }
}

/// The route that serves one path, as the route table announces it.
struct Routes {
    path: Path,
    announced: Option<origin::Routes>,
    source: Option<Source>,
}

impl Routes {
    /// Starts following the routes at exactly `path` in `table`.
    fn new(table: &origin::Consumer, path: &Path) -> Self {
        let announced = routes_under(table, path).ok();
        Self {
            path: path.clone(),
            announced,
            source: None,
        }
    }

    /// Returns where the route serving the path entered the node.
    fn source(&mut self) -> Option<Source> {
        let announced = self.announced.as_mut()?;
        while let Some(event) = announced.try_next() {
            if event.announce.prefix == self.path {
                self.source = live_route(&event).map(|announce| Source::of(&announce.route));
            }
        }
        self.source
    }
}

/// Returns the routes `table` announces at `path` and beneath it.
///
/// A scope is a set of prefixes, so a caller after the route at exactly
/// `path` skips the events of paths beneath it.
fn routes_under(table: &origin::Consumer, path: &Path) -> Result<origin::Routes, moq_net::Error> {
    let prefix = path
        .as_str()
        .parse::<Prefix>()
        .map_err(|_| moq_net::Error::Unauthorized)?;
    Ok(table.scope("", &Prefixes::from(prefix))?.routes())
}

impl Subscription {
    /// Creates a subscription that reads `broadcast`, resolved at `path` in `origin`.
    ///
    /// `pin` is the link that serves the subscription, if `origin` holds
    /// routes of other links too. `identity` is the one the subscription
    /// follows, if limited to one. Must run inside a tokio runtime.
    pub(crate) fn new(
        path: Path,
        origin: origin::Consumer,
        broadcast: broadcast::Consumer,
        pin: Option<LinkId>,
        identity: Option<Identity>,
        shared: Weak<Shared>,
    ) -> Self {
        let routes = Routes::new(&origin, &path);
        let current = watch::Sender::new(broadcast);
        let ended = CancellationToken::new();
        let keep_open = Arc::new(AtomicBool::new(false));
        let following = origin.follow(&path, identity.clone()).ok();
        let may_keep_open = identity.is_none() && following.is_some();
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
            keep_open.clone(),
            shutdown,
        ));
        Self {
            inner: Arc::new(SubscriptionInner {
                path,
                origin,
                current,
                ended,
                keep_open,
                may_keep_open,
                _follow: AbortOnDropHandle::new(follow),
                pin,
                routes: Mutex::new(routes),
                shared,
                claim: OnceLock::new(),
                ticket_link: OnceLock::new(),
                ticket_session: OnceLock::new(),
            }),
        }
    }

    /// Keeps `claim` alive for as long as the subscription lives.
    fn holding(self, claim: PathClaim) -> Self {
        self.inner.claim.set(claim).ok();
        self
    }

    /// Keeps `link` attached for as long as the subscription lives.
    fn holding_ticket_link(self, link: TicketLink) -> Self {
        self.inner.ticket_link.set(link).ok();
        self
    }

    /// Keeps `session` open for as long as the subscription lives.
    fn holding_ticket_session(self, session: TicketSession) -> Self {
        self.inner.ticket_session.set(session).ok();
        self
    }

    /// Returns the path this subscription resolves.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Returns the origin the path was resolved in.
    ///
    /// That is the node's route table, or, for a ticket read through its
    /// media relay or over a session its token opened, an origin that holds
    /// only what that link serves of the ticket.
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
                let source = self.inner.routes.lock().expect("poisoned").source()?;
                state.link_for(source)?
            }
        };
        Some((link, state.links.get(&link)?))
    }

    /// Keeps the subscription open while nothing serves the path, and returns it.
    ///
    /// For a path that sources take turns at, with gaps between the turns.
    /// Without this, the subscription closes once no route has served the
    /// path for a moment. With it, the subscription waits for the next route,
    /// and closes once the node shuts down. Meanwhile
    /// [`broadcast`](Self::broadcast) returns the ended broadcast. Every clone
    /// shares the setting, since they share one subscription: a clone that
    /// keeps open keeps the others open too, and a `RemoteBroadcast` made
    /// from any of them afterwards.
    ///
    /// Some subscriptions ignore it, since no new route can come: one pinned
    /// to one identity, as [`Session::subscribe`] returns, which closes with
    /// that identity, one that reads a ticket over a session its token
    /// opened, which is not dialed again, and one that has closed already.
    /// [`keeps_open`](Self::keeps_open) then reports `false`.
    #[must_use]
    pub fn keep_open(self) -> Self {
        let inner = &self.inner;
        if inner.may_keep_open
            && inner.ticket_session.get().is_none()
            && !inner.ended.is_cancelled()
        {
            inner.keep_open.store(true, Ordering::Relaxed);
        }
        self
    }

    /// Reports whether the subscription stays open while nothing serves the path.
    ///
    /// `false` once the subscription has closed. See
    /// [`keep_open`](Self::keep_open).
    #[must_use]
    pub fn keeps_open(&self) -> bool {
        self.inner.keep_open.load(Ordering::Relaxed) && !self.inner.ended.is_cancelled()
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
    /// [keeps open](Self::keep_open) ends once the node shuts down.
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
    keep_open: Arc<AtomicBool>,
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
                && keep_open.load(Ordering::Relaxed)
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
    if let Some(relay) = ticket.relay() {
        return subscribe_through_relay(node, ticket, relay).await;
    }
    let (peer, path) = (ticket.peer(), ticket.path());
    // A no-op for a path the node's grant policy already covers.
    let claim = node.claim_path(peer, path)?;
    let subscription = match ticket.token() {
        Some(token) => subscribe_presenting(node, path.clone(), peer, token.clone()).await?,
        None => subscribe(node, path.clone(), Reach::Both(peer)).await?,
    };
    Ok(subscription.holding(claim))
}

/// Resolves `path` for a ticket whose `token` the publisher `peer` is to see.
///
/// The token opens a session of the subscription's own, which announces
/// into an origin of the subscription rather than the route table and
/// closes with the subscription. A ticket comes from whoever shared it, so
/// its token must not decide what the node's other sessions with the
/// publisher may do. As in [`subscribe`], a route the table already
/// has answers at once, and a media relay the node attached stands in for a
/// publisher it cannot read from.
async fn subscribe_presenting(
    node: &Node,
    path: Path,
    peer: iroh::EndpointId,
    token: moq_net::auth::Token,
) -> Result<Subscription, Error> {
    check_path(&path)?;
    if node.shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let table = node.shared.table.consume();
    if let Ok(broadcast) = table.request(&path, None).await {
        debug!(%path, "resolved through an existing route");
        return Ok(subscription(&node.shared, path, table, broadcast));
    }
    if peer == node.shared.id {
        return Err(e!(Error::NoRoute { path }));
    }
    let relays = node.shared.state.lock().expect("poisoned").has_relays();
    let resolved = tokio::select! {
        resolved = routed(&table, &path) => resolved,
        direct = ticket_session(node, &path, peer, token) => match direct {
            Ok(subscription) => return Ok(subscription),
            Err(err) if relays => {
                info!(%path, error = %err, "publisher unreadable, waiting for a relay");
                routed(&table, &path).await
            }
            Err(err) => return Err(err),
        },
    };
    outcome(&node.shared, path, table, resolved)
}

/// Opens a session with `peer` that presents `token`, for one ticket subscription to `path`.
async fn ticket_session(
    node: &Node,
    path: &Path,
    peer: iroh::EndpointId,
    token: moq_net::auth::Token,
) -> Result<Subscription, Error> {
    let origin = TicketOrigin::new(&node.shared, path)?;
    let options = ConnectOptions::default().with_token(token);
    let session = node
        .connect_ticket(peer.into(), options, origin.scoped())
        .await?;
    let held = TicketSession { session, origin };
    let session = &held.session;
    let grant = session.grant();
    if !grant.allows_publish(path.as_str()) {
        return Err(Error::not_granted(path.clone(), peer, &grant));
    }
    let origin = held.origin.consume();
    let broadcast = tokio::select! {
        resolved = routed(&origin, path) => match resolved {
            Ok(broadcast) => broadcast,
            Err(moq_net::Error::Closed) => return Err(e!(Error::ShutDown)),
            Err(source) => return Err(e!(Error::Unresolved { path: path.clone(), source })),
        },
        closed = session.closed() => {
            return Err(match closed {
                Error::SessionClosed { source, .. } if refused(&source) => {
                    e!(Error::Refused { source })
                }
                _ => e!(Error::NotAnnounced { path: path.clone() }),
            });
        }
    };
    debug!(%path, peer = %peer.fmt_short(), link = %session.inner.link, "reading a ticket over its own session");
    let subscription = Subscription::new(
        path.clone(),
        origin,
        broadcast,
        Some(session.inner.link),
        None,
        Arc::downgrade(&node.shared),
    );
    Ok(subscription.holding_ticket_session(held))
}

/// Resolves the broadcast `ticket` names through the media relay `relay`.
///
/// A receive-only link to the relay requests the ticket, without its relay
/// and token, as its path. The relay serves the broadcast there, pulled from
/// the publisher or pushed to it, and the subscription reads it at that
/// name, from the link alone. Fails if the ticket's peer does not own its
/// path, since what the relay serves there is taken for that peer's, and
/// if the first dial of the relay fails. Once connected, waits until the
/// relay serves the broadcast.
async fn subscribe_through_relay(
    node: &Node,
    ticket: &BroadcastTicket,
    relay: iroh::EndpointId,
) -> Result<Subscription, Error> {
    if !node.owns(ticket.peer(), ticket.path()) {
        return Err(e!(Error::NotOwner {
            path: ticket.path().clone(),
            peer: ticket.peer(),
        }));
    }
    let name = BroadcastTicket::at(ticket.peer(), ticket.path().clone()).to_string();
    let path = Path::new(&name).map_err(|_| e!(Error::InvalidPath { path: name }))?;
    let link = relay::attach_ticket(node, relay, &path, ticket.token().cloned())?;
    info!(relay = %relay.fmt_short(), path = %ticket.path(), "watching a ticket through its media relay");
    let origin = link.origin();
    let mut status = link.status();
    // The link redials a relay it lost, but a relay it never reached fails
    // the subscribe, as a publisher that cannot be dialed does.
    let failed = async {
        let mut connected = false;
        loop {
            match status.get() {
                RelayStatus::Refused(refusal) => return e!(Error::RelayRefused { relay, refusal }),
                RelayStatus::Detached => return e!(Error::ShutDown),
                RelayStatus::Reconnecting if !connected => {
                    return e!(Error::RelayUnreachable { relay });
                }
                RelayStatus::Connected => connected = true,
                _ => {}
            }
            if status.updated().await.is_err() {
                return e!(Error::ShutDown);
            }
        }
    };
    let broadcast = tokio::select! {
        resolved = routed(&origin, &path) => match resolved {
            Ok(broadcast) => broadcast,
            Err(moq_net::Error::Closed) => return Err(e!(Error::ShutDown)),
            Err(source) => return Err(e!(Error::Unresolved { path, source })),
        },
        err = failed => return Err(err),
    };
    let subscription = Subscription::new(
        path,
        origin,
        broadcast,
        Some(link.id()),
        None,
        Arc::downgrade(&node.shared),
    );
    Ok(subscription.holding_ticket_link(link))
}

/// Returns the route table as direct sessions fill it, without media relays' routes.
pub(crate) fn direct_view(table: &origin::Producer) -> origin::Consumer {
    table.clone().with_link(Link::Upstream).consume()
}

/// Waits for a route to `path` that entered from a hop `from` accepts, and returns its identity.
pub(crate) async fn announced_by(
    view: &origin::Consumer,
    path: &Path,
    from: impl Fn(Hop) -> bool,
) -> Result<Identity, moq_net::Error> {
    let mut announced = routes_under(view, path)?;
    while let Some(event) = announced.next().await {
        if event.announce.prefix == *path
            && let Some(announce) = live_route(&event)
            && Hop::of_route(Source::of(&announce.route)).is_some_and(&from)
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
pub(crate) async fn subscribe(
    node: &Node,
    path: Path,
    reach: Reach,
) -> Result<Subscription, Error> {
    check_path(&path)?;
    if node.shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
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
            let closed = tokio::select! {
                resolved = &mut routed => return outcome(&node.shared, path, table, resolved),
                closed = session.closed() => closed,
            };
            if !relays {
                return Err(match closed {
                    Error::SessionClosed { source, .. } if refused(&source) => {
                        e!(Error::Refused { source })
                    }
                    _ => e!(Error::NotAnnounced { path }),
                });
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

/// Reports whether a session closed with `code` because the peer refused it.
fn refused(code: &moq_net::Error) -> bool {
    use moq_net::{Error, SessionError};
    matches!(
        code,
        Error::Unauthorized
            | Error::App(_)
            | Error::Session(
                SessionError::Unauthorized
                    | SessionError::Expired
                    | SessionError::MalformedAuthToken
                    | SessionError::App(_)
            )
    )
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
    Subscription::new(path, table, broadcast, None, None, Arc::downgrade(shared))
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
        keep_open: Arc<AtomicBool>,
        shutdown: CancellationToken,
        _task: AbortOnDropHandle<()>,
    }

    impl Followed {
        /// Resolves `path` in `table` and follows it, pinned to `identity` if given.
        async fn start(table: &origin::Producer, path: &str, identity: Option<Identity>) -> Self {
            let path = Path::new(path).expect("a path");
            let consumer = table.consume();
            let broadcast =
                tokio::time::timeout(TIMEOUT, consumer.request(&path, identity.clone()))
                    .await
                    .expect("resolved in time")
                    .expect("a route serves the path");
            let current = watch::Sender::new(broadcast);
            let ended = CancellationToken::new();
            let keep_open = Arc::new(AtomicBool::new(false));
            let shutdown = CancellationToken::new();
            let following = consumer.follow(&path, identity.clone()).ok();
            let task = tokio::spawn(follow(
                path,
                consumer,
                identity,
                following,
                current.clone(),
                ended.clone(),
                keep_open.clone(),
                shutdown.clone(),
            ));
            Self {
                current,
                ended,
                keep_open,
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
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 5);
        let followed = Followed::start(&table, "cam", None).await;
        assert_eq!(followed.identity(), Some(first.identity()));

        let second = route(&table, "cam", 1);
        followed.moves_to(&second.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test]
    async fn an_ending_instance_hands_over_to_one_that_remains() {
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 1);
        let second = route(&table, "cam", 5);
        let followed = Followed::start(&table, "cam", None).await;
        assert_eq!(followed.identity(), Some(first.identity()));

        drop(first);
        followed.moves_to(&second.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test]
    async fn a_successor_that_routes_just_after_the_end_takes_over() {
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", None).await;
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
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 5);
        let path = Path::new("cam").expect("a path");
        let consumer = table.consume();
        let broadcast = tokio::time::timeout(TIMEOUT, consumer.request(&path, None))
            .await
            .expect("resolved in time")
            .expect("a route serves the path");
        let subscription = Subscription::new(path, consumer, broadcast, None, None, Weak::new());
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
        let table = moq_tokio::origin::spawn();
        let only = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", None).await;

        drop(only);
        followed.ends().await;
    }

    #[tokio::test]
    async fn a_subscription_kept_open_waits_through_a_gap() {
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", None).await;
        followed.keep_open.store(true, Ordering::Relaxed);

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
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", None).await;
        followed.keep_open.store(true, Ordering::Relaxed);

        drop(first);
        tokio::time::sleep(REASK_PAUSE * 3).await;
        assert!(!followed.ended.is_cancelled());
        followed.shutdown.cancel();
        followed.ends().await;
    }

    /// Returns a subscription to `path` in `table`, pinned to `identity` if given.
    async fn subscription(
        table: &origin::Producer,
        path: &str,
        identity: Option<Identity>,
    ) -> Subscription {
        let path = Path::new(path).expect("a path");
        let consumer = table.consume();
        let broadcast = tokio::time::timeout(TIMEOUT, consumer.request(&path, identity.clone()))
            .await
            .expect("resolved in time")
            .expect("a route serves the path");
        Subscription::new(path, consumer, broadcast, None, identity, Weak::new())
    }

    #[tokio::test]
    async fn keep_open_is_shared_by_clones_and_ignored_once_closed_or_pinned() {
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 1);

        let open = subscription(&table, "cam", None).await;
        let clone = open.clone().keep_open();
        assert!(clone.keeps_open());
        assert!(open.keeps_open(), "a clone shares the setting");

        let pinned = subscription(&table, "cam", Some(first.identity()))
            .await
            .keep_open();
        assert!(!pinned.keeps_open(), "a pinned subscription keeps open");

        let ended = subscription(&table, "cam", None).await;
        drop(first);
        tokio::time::timeout(TIMEOUT, ended.closed())
            .await
            .expect("the subscription ended in time");
        let ended = ended.keep_open();
        assert!(!ended.keeps_open(), "a closed subscription keeps open");
        assert!(open.keeps_open(), "a kept-open one closed in the gap");
    }

    #[tokio::test]
    async fn a_pinned_subscription_kept_open_still_ends_with_its_instance() {
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", Some(first.identity())).await;
        followed.keep_open.store(true, Ordering::Relaxed);

        drop(first);
        followed.ends().await;
    }

    #[tokio::test]
    async fn a_pinned_subscription_never_moves_to_another_instance() {
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 5);
        let followed = Followed::start(&table, "cam", Some(first.identity())).await;

        let _second = route(&table, "cam", 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(followed.identity(), Some(first.identity()));
        drop(first);
        followed.ends().await;
    }

    #[tokio::test]
    async fn a_pinned_subscription_stays_while_its_instance_serves() {
        let table = moq_tokio::origin::spawn();
        let first = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam", Some(first.identity())).await;

        let other = route(&table, "other", 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!followed.ended.is_cancelled());
        drop((first, other));
        followed.ends().await;
    }
}
