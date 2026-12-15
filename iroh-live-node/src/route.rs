//! The route table, and the subscriptions that resolve paths in it.
//!
//! Every link announces straight into the node's route table. A session's
//! subscriber is the table tagged [`Link::Peer`](origin::Link::Peer), gated by the session's
//! grant. A media relay's subscriber is the table tagged [`Link::Upstream`](origin::Link::Upstream).
//! Every link serves the table's local view, which hides both, so no route
//! learned on one link is offered on another. Which link a route came from is
//! the node id its route reports,
//! [`RouteInfo::peer_node`](origin::RouteInfo::peer_node).

use std::{
    collections::BTreeSet,
    future::IntoFuture,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use iroh::EndpointId;
use moq_ext_access::{PeerGroupId, may_claim};
use moq_net::{
    NodeId, Path, Prefix, Prefixes, broadcast,
    origin::{self, RouteEvent, RouteKind},
};
use n0_error::e;
use n0_future::{FuturesUnordered, StreamExt, boxed::BoxFuture, task::AbortOnDropHandle};
use serde::de::DeserializeOwned;
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span};

use crate::{
    Error, LinkId, Node, PathClaim, ServingLink, Session, ValueReader,
    node::Shared,
    publish::check_path,
    state::{LinkEntry, State},
};

/// The pause before asking the table again once a broadcast ended.
///
/// A successor, such as a second session with the publisher that may
/// announce only once the first ends, needs a moment to enter the table.
const REASK_PAUSE: Duration = Duration::from_millis(100);

/// How long a probe waits for the peer's track listing, and the least time between two probes.
const REPROBE_PAUSE: Duration = Duration::from_secs(1);

/// The longest pause between two probes while a route covers a path the peer does not serve.
const MAX_REPROBE_PAUSE: Duration = Duration::from_secs(30);

/// How long a read under a peer group's root waits for a trusted media relay after the member failed it.
const RELAY_GRACE: Duration = Duration::from_secs(5);

/// Which routes may serve a subscription.
///
/// Set with [`SubscribeBuilder::source`]. The [crate docs](crate) explain
/// what each link is trusted with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
    /// Any route: the publisher's sessions, and attached media relays.
    ///
    /// Outside peer group roots it follows the route table, dialing the
    /// publisher and waiting on media relays at the same time. Every media
    /// relay that [consumes](crate::RelayConfig::consume) is trusted with
    /// every path outside the roots. On a path no peer owns with a named
    /// publisher, and from this node itself, it reads as [`Source::Direct`]
    /// does.
    ///
    /// Under a peer group's root it reads over the member's own session, and
    /// over the session of a media relay [trusted](crate::RelayConfig::trusted_roots)
    /// under that root. If the member cannot serve the path, it waits a few
    /// seconds for such a relay, then fails as [`Source::Direct`] does.
    #[default]
    Any,
    /// Only the publisher's own sessions with this node, never a media relay or another peer.
    ///
    /// Dials the publisher, waits until it serves the path, and reads every
    /// request over its session. When that session ends, another session
    /// with the publisher that serves the path carries the subscription on,
    /// and [`SubscribeBuilder::redial`] dials one if none is open. A read of
    /// this node's own path resolves its own publication.
    Direct,
    /// Only attached media relays, read over their sessions. Never dials the publisher.
    ///
    /// Outside peer group roots every media relay that
    /// [consumes](crate::RelayConfig::consume) may serve. Under a root only
    /// one [trusted](crate::RelayConfig::trusted_roots) under it may, and only
    /// a current member's path. Waits until one serves the path. Fails with
    /// [`Error::NoRoute`] without such a relay attached, and on a path no peer
    /// owns when the read names its publisher.
    Relays,
}

/// A builder for a single subscription, from [`Node::subscribe`] or [`Node::subscribe_ticket`].
///
/// By default the publisher is the path's owner and [`Source::Any`] serves
/// the path. Awaiting the builder subscribes.
///
/// # Examples
///
/// ```no_run
/// # async fn run(node: iroh_live_node::Node, peer: iroh::EndpointId)
/// # -> Result<(), iroh_live_node::Error> {
/// use iroh_live_node::Source;
///
/// let path = node.path_for(peer, "camera")?;
/// // Dials the owner the path names, or takes a media relay's route.
/// let any = node.subscribe(path.clone()).await?;
/// // Only from the publisher itself, never through a media relay.
/// let direct = node.subscribe(path).source(Source::Direct).await?;
/// // A path no peer owns names its publisher with `from`.
/// let shared = node.subscribe("spaces/board").from(peer).await?;
/// # drop((any, direct, shared));
/// # Ok(())
/// # }
/// ```
#[must_use = "a subscribe builder does nothing until awaited"]
#[derive(derive_more::Debug)]
pub struct SubscribeBuilder<'a> {
    #[debug(skip)]
    node: &'a Node,
    path: Result<Path, Error>,
    publisher: Option<EndpointId>,
    source: Source,
    redial: bool,
}

impl<'a> SubscribeBuilder<'a> {
    /// Returns a builder that resolves `path`.
    pub(crate) fn new(node: &'a Node, path: Result<Path, Error>) -> Self {
        Self {
            node,
            path,
            publisher: None,
            source: Source::Any,
            redial: false,
        }
    }

    /// Names the publisher, the peer whose sessions answer the read.
    ///
    /// Defaults to the path's owner under the node's convention or a peer
    /// group's root. Without an owner, nothing is dialed: [`Source::Any`] only
    /// waits on media relays, and [`Source::Direct`] fails with
    /// [`Error::NoRoute`]. Awaiting the builder fails with
    /// [`Error::NotOwner`] if the path names another owner.
    ///
    /// The read guarantees which links answer, not who first published. On
    /// a path no peer owns, any granted peer may publish, so only this peer's
    /// own sessions answer. On an owned path the ownership clamp keeps other
    /// peers off it, so a media relay this node trusts there may answer too.
    /// A peer that forwards broadcasts of others vouches for what it serves.
    pub fn from(mut self, publisher: EndpointId) -> Self {
        self.publisher = Some(publisher);
        self
    }

    /// Says which routes may serve the broadcast.
    ///
    /// Defaults to [`Source::Any`]. Under a peer group's root every source
    /// reads over a session: the member's own, or that of a media relay
    /// [trusted](crate::RelayConfig::trusted_roots) under the root.
    pub fn source(mut self, source: Source) -> Self {
        self.source = source;
        self
    }

    /// Redials the publisher once whenever no session with it serves the read any more.
    ///
    /// Applies only to a read over the publisher's sessions, as
    /// [`Source::Direct`] makes. Off by default: such a read ends once no
    /// session serves the path. With it, the node dials the publisher once,
    /// and the subscription ends if the new session does not serve the path
    /// within two seconds.
    pub fn redial(mut self) -> Self {
        self.redial = true;
        self
    }
}

impl IntoFuture for SubscribeBuilder<'_> {
    type Output = Result<Subscription, Error>;
    type IntoFuture = BoxFuture<Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let node = self.node.clone();
        Box::pin(async move {
            let path = self.path?;
            check_path(&path)?;
            let shared = &node.shared;
            let (root, owner) = {
                let state = shared.state.lock().expect("poisoned");
                (state.root_at(&path), state.owner_of(&path))
            };
            let publisher = self.publisher.or(owner);
            if let (Some(owner), Some(publisher)) = (owner, publisher)
                && owner != publisher
            {
                return Err(e!(Error::NotOwner {
                    path,
                    peer: publisher
                }));
            }
            // On a path no peer owns, the clamp lets any peer granted the path
            // publish there, so only the named publisher's own sessions may
            // answer. A named publisher here came from `from`.
            let source = match self.source {
                source if root.is_some() || owner.is_some() || publisher.is_none() => source,
                Source::Relays => return Err(e!(Error::NoRoute { path })),
                _ => Source::Direct,
            };
            let mode = match (source, root, publisher) {
                (Source::Relays, ..) => Mode::Sessions {
                    peer: None,
                    relays: true,
                },
                // This node's own path is never read from another link, as
                // a consuming media relay may announce it too.
                (Source::Direct | Source::Any, _, Some(peer)) if peer == shared.id => Mode::Local,
                (Source::Direct, _, Some(peer)) => Mode::Sessions {
                    peer: Some(peer),
                    relays: false,
                },
                (Source::Any, Some(_), Some(peer)) => Mode::Sessions {
                    peer: Some(peer),
                    relays: true,
                },
                (Source::Any, None, publisher) => Mode::Table(publisher),
                // A direct read without a publisher, or a path under a root
                // that names no member.
                (_, _, None) => return Err(e!(Error::NoRoute { path })),
            };
            let read = Read {
                mode,
                root,
                redial: self.redial,
            };
            // `Node::subscribe` says when a read claims its path.
            let claim = match mode.publisher() {
                Some(peer) if may_claim(&*shared.paths, &peer, path.as_str()) => {
                    Some(node.claim_path(peer, &path)?)
                }
                _ => None,
            };
            subscribe(&node, path, read, claim).await
        })
    }
}

/// A path resolved by [`Node::subscribe`], and the broadcast that serves it.
///
/// A read of the route table, [`Source::Any`] outside peer group roots,
/// follows whatever serves the path, moving between routes of one identity
/// without ending and switching to another identity that takes the path
/// over. Every other read is pinned: it reads over one session at a time,
/// moves only to another session its [`Source`] allows, and ends once none
/// serves the path. A read also ends at once when the peer group whose root
/// covered its path changes, when the member it reads leaves that peer
/// group, and when a media relay it reads over may no longer serve the path.
/// Stop on [`closed`](Self::closed): moq cannot close a broadcast read over a
/// session, so a clone taken earlier keeps reading until dropped.
///
/// Cheap to clone.
///
/// # Examples
///
/// ```no_run
/// # async fn run(node: iroh_live_node::Node, peer: iroh::EndpointId)
/// # -> Result<(), iroh_live_node::Error> {
/// let subscription = node.subscribe(node.path_for(peer, "camera")?).await?;
/// let broadcast = subscription.broadcast();
/// # drop(broadcast);
/// // Resolves once no route serves the path any more.
/// subscription.closed().await;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, derive_more::Debug)]
#[debug("Subscription({}, pinned {})", inner.path, inner.link.is_some())]
pub struct Subscription {
    inner: Arc<SubscriptionInner>,
}

/// What every clone of a [`Subscription`] shares.
struct SubscriptionInner {
    path: Path,
    /// The broadcast [`Subscription::broadcast`] returns, which the follow task updates.
    current: watch::Sender<broadcast::Consumer>,
    /// Cancelled once nothing serves the path.
    ended: CancellationToken,
    /// Follows the path for as long as the subscription lives.
    _follow: AbortOnDropHandle<()>,
    /// The link whose session the subscription reads over, for a read pinned to sessions.
    link: Option<Arc<Mutex<LinkId>>>,
    /// The route serving the path, as the table announces it.
    routes: Mutex<Routes>,
    shared: Weak<Shared>,
    /// The claim that lets the publisher announce the path, until the subscription ends or drops.
    ///
    /// The follow task holds it weakly and gives it back as it ends, and
    /// dropping the last handle gives it back at once.
    _claim: Arc<Mutex<Option<PathClaim>>>,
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

/// Which links may serve a read, worked out once as it starts.
///
/// The first broadcast, every later one and the end of the read all follow it.
#[derive(Debug, Clone, Copy)]
struct Read {
    mode: Mode,
    /// The peer group whose root covered the path as the read started, or `None` outside every root.
    ///
    /// Which links a read trusts depends on it, so the read fails while it
    /// waits, and ends once it reads, when another peer group or none covers
    /// the path. Without that, a route from any consuming media relay would
    /// pass once the root goes.
    root: Option<PeerGroupId>,
    /// Whether to dial the publisher once when no session serves the path.
    redial: bool,
}

/// The links a [`Read`] reads over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Whatever the route table picks, outside every root, dialing the publisher if one is known.
    Table(Option<EndpointId>),
    /// This node's own publication.
    Local,
    /// Read over one session at a time: `peer`'s own, and with `relays` those of media relays that may serve the path.
    Sessions {
        peer: Option<EndpointId>,
        relays: bool,
    },
}

impl Mode {
    /// Returns the publisher the read may dial.
    fn publisher(self) -> Option<EndpointId> {
        match self {
            Self::Table(peer) | Self::Sessions { peer, .. } => peer,
            Self::Local => None,
        }
    }

    /// Reports whether the sessions of media relays that may serve the path may carry the read.
    fn relays(self) -> bool {
        matches!(self, Self::Sessions { relays: true, .. })
    }
}

impl Subscription {
    /// Creates a subscription that reads `broadcast`, resolved at `path` in `origin` for `read`, and holds `claim` until it ends.
    ///
    /// With a `link`, `broadcast` was read over that link's session, and the
    /// subscription moves only to another session `read` allows. Without one
    /// it follows `origin`. Must run inside a tokio runtime.
    fn new(
        path: Path,
        origin: origin::Consumer,
        broadcast: broadcast::Consumer,
        read: Read,
        link: Option<LinkId>,
        claim: Option<PathClaim>,
        shared: Weak<Shared>,
    ) -> Self {
        let routes = Routes::new(&origin, &path);
        let current = watch::Sender::new(broadcast);
        let ended = CancellationToken::new();
        let link = link.map(|link| Arc::new(Mutex::new(link)));
        let claim = Arc::new(Mutex::new(claim));
        let follow = {
            let (path, shared, current, ended) =
                (path.clone(), shared.clone(), current.clone(), ended.clone());
            let (link, held) = (link.clone(), Arc::downgrade(&claim));
            async move {
                match link {
                    Some(link) => {
                        follow_pinned(path, origin, read, shared, current, link, ended).await;
                    }
                    None => follow(path, origin, read.root, shared, current, ended).await,
                }
                if let Some(held) = held.upgrade() {
                    held.lock().expect("poisoned").take();
                }
            }
        };
        Self {
            inner: Arc::new(SubscriptionInner {
                path,
                current,
                ended,
                _follow: AbortOnDropHandle::new(tokio::spawn(follow)),
                link,
                routes: Mutex::new(routes),
                shared,
                _claim: claim,
            }),
        }
    }

    /// Returns the path this subscription resolves.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Returns the broadcast that serves the path now.
    ///
    /// A later call may return a newer broadcast than an earlier one, and a
    /// closed one once the subscription has ended. Drop the broadcast when
    /// the subscription [closes](Self::closed): one read over a media relay
    /// stays open after the read lost its standing. For
    /// media, `iroh_live::media::SubscriptionExt::remote_broadcast` reads it
    /// as a `RemoteBroadcast` that adapts to the serving link.
    #[must_use]
    pub fn broadcast(&self) -> broadcast::Consumer {
        self.inner.current.borrow().clone()
    }

    /// Returns the broadcasts that serve the path: the one now, then each later one.
    ///
    /// Yields a broadcast whenever the subscription moves to another one,
    /// such as another session or a new publisher instance, and ends once the
    /// subscription [closes](Self::closed). It never yields a route the
    /// subscription would not move to, so a pinned read stays on the sessions
    /// it may read over. The stream keeps the subscription open.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use n0_future::StreamExt;
    ///
    /// # async fn run(subscription: iroh_live_node::Subscription) {
    /// let mut broadcasts = subscription.broadcasts();
    /// while let Some(broadcast) = broadcasts.next().await {
    ///     // Read `broadcast` until the next one arrives.
    /// #   drop(broadcast);
    /// }
    /// // The subscription has closed.
    /// # }
    /// ```
    pub fn broadcasts(
        &self,
    ) -> impl n0_future::Stream<Item = broadcast::Consumer> + Send + Unpin + 'static {
        let mut current = self.inner.current.subscribe();
        let first = current.borrow_and_update().clone();
        let later = n0_future::stream::unfold(
            (self.clone(), current),
            |(subscription, mut current)| async move {
                tokio::select! {
                    biased;
                    () = subscription.closed() => None,
                    // The subscription holds the sender, so this never fails.
                    Ok(()) = current.changed() => {
                        let next = current.borrow_and_update().clone();
                        Some((next, (subscription, current)))
                    }
                }
            },
        );
        n0_future::stream::once(first).chain(Box::pin(later))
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
        let link = match &self.inner.link {
            Some(link) => *link.lock().expect("poisoned"),
            None => {
                let hop = self.inner.routes.lock().expect("poisoned").hop()?;
                state.link_with_hop(hop)?
            }
        };
        Some((link, state.links.get(&link)?))
    }

    /// Waits until nothing serves the path.
    ///
    /// A pinned read ends once no session it may read over serves the path.
    /// Cancellation safe.
    pub async fn closed(&self) {
        self.inner.ended.cancelled().await;
    }
}

/// Resolves once the peer group whose root covers `path` is no longer `root`.
///
/// Never resolves once the node is gone, as nothing changes then.
async fn root_moves(shared: &Weak<Shared>, path: &Path, root: Option<PeerGroupId>) {
    let moved = |shared: &Shared| shared.state.lock().expect("poisoned").root_at(path) != root;
    let mut links = match shared.upgrade() {
        Some(shared) => {
            let state = shared.state.lock().expect("poisoned");
            if state.root_at(path) != root {
                return;
            }
            state.watch_links()
        }
        None => return std::future::pending().await,
    };
    // Adding or removing a peer group changes the links' grants.
    while links.changed().await.is_ok() {
        if shared.upgrade().is_some_and(|shared| moved(&shared)) {
            return;
        }
    }
    std::future::pending().await
}

/// Follows `path` in `origin` and keeps `current` on what serves it, until nothing does.
///
/// moq moves between routes of one identity by itself, and hands out each
/// identity that takes the path over. Once the broadcast ends, this asks the
/// table again after [`REASK_PAUSE`], and ends if no route serves the path.
/// It also ends once the peer group whose root covers the path is no longer
/// `root`: a read of the route table, made outside every root, ends when one
/// comes to cover the path, since reads there go over the members' sessions
/// alone, and a read of this node's own publication ends with its peer group.
async fn follow(
    path: Path,
    origin: origin::Consumer,
    root: Option<PeerGroupId>,
    shared: Weak<Shared>,
    current: watch::Sender<broadcast::Consumer>,
    ended: CancellationToken,
) {
    let _ended = ended.drop_guard();
    let mut following = origin.follow(&path, None).ok();
    // Checks first, since the root may have changed between the read and the watch.
    let rooted = root_moves(&shared, &path, root);
    tokio::pin!(rooted);
    loop {
        let serving = current.borrow().clone();
        let taken = async {
            match following.as_mut() {
                Some(following) => following.available().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = &mut rooted => {
                info!(%path, "the peer group covering the path changed, ending the read");
                return;
            }
            taken = taken => match taken {
                // The cursor starts with what serves the path now, usually
                // the broadcast the read resolved. A takeover is another
                // identity, so only a live broadcast of the same one is no change.
                Ok(Some(next)) if !next.is_closed() && !same_broadcast(&next, &serving) => {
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

/// Reports whether `next` is `serving`, or another handle of its identity while `serving` is live.
fn same_broadcast(next: &broadcast::Consumer, serving: &broadcast::Consumer) -> bool {
    let identity = next.info().identity.as_ref();
    next.is_clone(serving)
        || (identity.is_some()
            && identity == serving.info().identity.as_ref()
            && !serving.is_closed())
}

/// What wakes a [`follow_pinned`] read.
enum Wake {
    /// The broadcast ended, or the link may no longer serve the path but another session may.
    CarryOn,
    /// The read ends at once, for the reason given.
    End(&'static str),
    /// A probe of the peer is due.
    Probe,
    /// Nothing that needs an answer.
    Nothing,
}

/// Checks under one lock whether `read` may still go over `link` at `path`.
///
/// The read ends at once when the root it was made under changes, when the
/// media relay `link` may no longer serve the path, and under a root when
/// the member `link` reads leaves the peer group: carrying on would let the
/// read live on if the member is listed again soon. Otherwise a link that
/// may no longer serve the path, or is gone, lets another session carry the
/// read on.
fn standing(shared: &Weak<Shared>, link: LinkId, path: &Path, read: Read) -> Wake {
    let Some(shared) = shared.upgrade() else {
        return Wake::CarryOn;
    };
    let state = shared.state.lock().expect("poisoned");
    if state.root_at(path) != read.root {
        return Wake::End("the peer group covering the path changed");
    }
    if state.may_serve(link, path) {
        return Wake::Nothing;
    }
    match state.links.get(&link).map(LinkEntry::kind) {
        Some(crate::LinkKind::Relay) => Wake::End("the media relay may no longer serve the path"),
        Some(crate::LinkKind::Direct) if read.root.is_some() => {
            Wake::End("the member left the peer group")
        }
        // A relay link removed counts as direct: removing it closes its
        // session first, which ends the broadcast anyway.
        _ => {
            debug!(%path, %link, "the link may no longer serve the path");
            Wake::CarryOn
        }
    }
}

/// Ends a pinned read at once, and hands out a closed broadcast in place of the one it read.
///
/// Cancels `ended` first, so [`Subscription::broadcasts`] ends rather than
/// yield the closed broadcast.
fn end_now(current: &watch::Sender<broadcast::Consumer>, ended: &CancellationToken) {
    ended.cancel();
    let closed = broadcast::Info::new().produce();
    let consumer = closed.consume();
    closed.close();
    current.send_replace(consumer);
}

/// Follows `path` over the sessions `read` allows, and keeps `current` and `link` on the serving one.
///
/// A broadcast read over a session stays open when the peer only stops
/// offering the path, so a route change at the path in `origin` asks the
/// peer whether it still serves it, at most once per [`REPROBE_PAUSE`]. A
/// change of the link's grant, or of the peer group the path lies under,
/// checks that the link may still serve the path. Once the broadcast ends or
/// the peer withdraws it, or a direct link may no longer serve it,
/// [`carry_on`] looks for another session, and this ends if none serves the
/// path. It ends at once when the root the read was made under changes, when
/// the member it reads leaves the peer group, or when a media relay's link
/// may no longer serve the path: moq aborts a direct session's broadcasts
/// when its grant narrows, but nothing aborts one read over a media relay.
/// However the read ends, [`Subscription::broadcast`] returns a closed
/// broadcast from then on, since the one read last may still be open.
async fn follow_pinned(
    path: Path,
    origin: origin::Consumer,
    read: Read,
    shared: Weak<Shared>,
    current: watch::Sender<broadcast::Consumer>,
    link: Arc<Mutex<LinkId>>,
    ended: CancellationToken,
) {
    let _ended = ended.clone().drop_guard();
    read_pinned(path, origin, read, shared, &current, link).await;
    end_now(&current, &ended);
}

/// Keeps `current` and `link` on the session serving `path` for [`follow_pinned`], until the read ends.
async fn read_pinned(
    path: Path,
    origin: origin::Consumer,
    read: Read,
    shared: Weak<Shared>,
    current: &watch::Sender<broadcast::Consumer>,
    link: Arc<Mutex<LinkId>>,
) {
    let Some(mut links) = shared
        .upgrade()
        .map(|shared| shared.state.lock().expect("poisoned").watch_links())
    else {
        return;
    };
    let mut routes = routes_under(&origin, &path).ok();
    let mut noted_unlisted = false;
    loop {
        let serving = current.borrow().clone();
        let serving_link = *link.lock().expect("poisoned");
        // The read that found this broadcast asked the peer just now.
        let mut probed = Instant::now();
        let mut probe: Option<Instant> = None;
        // A grant may have changed between the read and the watch.
        let mut wake = standing(&shared, serving_link, &path, read);
        loop {
            match wake {
                Wake::CarryOn => break,
                Wake::End(reason) => {
                    info!(%path, link = %serving_link, reason, "ending the read");
                    return;
                }
                Wake::Probe => {
                    probe = None;
                    probed = Instant::now();
                    match peer_serves(&serving).await {
                        Ok(Serves::Yes) => {}
                        Ok(Serves::Unlisted) => {
                            if !std::mem::replace(&mut noted_unlisted, true) {
                                debug!(%path, "the peer cannot list its tracks, so only the end of the broadcast ends the read");
                            }
                        }
                        Ok(Serves::No) | Err(_) => {
                            debug!(%path, "the publisher no longer serves the path over the session");
                            break;
                        }
                    }
                }
                Wake::Nothing => {}
            }
            let changed = async {
                match routes.as_mut() {
                    Some(routes) => routes.next().await,
                    None => std::future::pending().await,
                }
            };
            let due = probe.unwrap_or_else(Instant::now);
            wake = tokio::select! {
                _ = serving.closed() => Wake::CarryOn,
                changed = links.changed() => match changed {
                    Ok(()) => standing(&shared, serving_link, &path, read),
                    Err(_) => Wake::CarryOn,
                },
                event = changed => match event {
                    // Any link may announce at the path, so a route change
                    // only schedules a probe of the peer.
                    Some(event) if event.announce.prefix == path => {
                        probe.get_or_insert_with(|| (probed + REPROBE_PAUSE).max(Instant::now()));
                        Wake::Nothing
                    }
                    Some(_) => Wake::Nothing,
                    // The route table closed with the node.
                    None => {
                        routes = None;
                        Wake::Nothing
                    }
                },
                () = tokio::time::sleep_until(due), if probe.is_some() => Wake::Probe,
            };
        }
        tokio::time::sleep(REASK_PAUSE).await;
        let Some((next_link, next)) = carry_on(&shared, &origin, &path, read).await else {
            return;
        };
        // The standing may have changed while the next session was read.
        match standing(&shared, next_link, &path, read) {
            Wake::Nothing => {}
            Wake::End(reason) => {
                info!(%path, link = %next_link, reason, "ending the read");
                return;
            }
            _ => {
                debug!(%path, link = %next_link, "the next session may no longer serve the path");
                return;
            }
        }
        if next_link == serving_link
            && !serving.is_closed()
            && next.info().identity == serving.info().identity
        {
            debug!(%path, link = %next_link, "the session still serves the same broadcast");
            continue;
        }
        debug!(%path, link = %next_link, "another session serves the path");
        *link.lock().expect("poisoned") = next_link;
        current.send_replace(next);
    }
}

/// Returns a session `read` allows that serves `path` within two [`REPROBE_PAUSE`]s, and the broadcast read over it.
///
/// Tries an open session with the publisher, then the sessions of media
/// relays that may serve the path, then, if `read` says to redial and no
/// session with the publisher was open, one dial of the publisher.
async fn carry_on(
    shared: &Weak<Shared>,
    view: &origin::Consumer,
    path: &Path,
    read: Read,
) -> Option<(LinkId, broadcast::Consumer)> {
    let shared = shared.upgrade()?;
    let within = 2 * REPROBE_PAUSE;
    let open = read.mode.publisher().and_then(|peer| {
        shared
            .sessions
            .get()
            .into_iter()
            .find(|session| session.peer() == peer && !session.is_closing())
    });
    if let Some(session) = &open
        && let Ok(Ok((_, broadcast))) = tokio::time::timeout(within, session.read(path)).await
    {
        return Some((session.inner.link, broadcast));
    }
    if read.mode.relays()
        && let Ok(Ok(found)) =
            tokio::time::timeout(within, relayed(&shared, view, path, read.root)).await
    {
        return Some(found);
    }
    let peer = read
        .mode
        .publisher()
        .filter(|_| read.redial && open.is_none())?;
    debug!(peer = %peer.fmt_short(), "no session with the publisher is left, redialing");
    let session = match shared.connect(peer.into(), Default::default()).await {
        Ok(session) => session,
        Err(err) => {
            debug!(peer = %peer.fmt_short(), error = %err, "the redial failed");
            return None;
        }
    };
    match tokio::time::timeout(within, session.read(path)).await {
        Ok(Ok((_, broadcast))) => Some((session.inner.link, broadcast)),
        _ => None,
    }
}

/// Waits until a media relay that may serve `path` serves it over its session, and returns the broadcast read over it.
///
/// Reads over the session of each relay link [`State::may_serve`] allows,
/// for a read made under `root`, as it comes up, so no route another link
/// announced, a direct peer's or an untrusted media relay's included, ever
/// answers. A link whose read failed is read again once the links change, or
/// after a pause that doubles from [`REPROBE_PAUSE`] up to
/// [`MAX_REPROBE_PAUSE`] while reads keep failing, since a relay may fail one
/// read while its session stays up. Fails with [`Error::ShutDown`] once the
/// node shuts down.
async fn relayed(
    shared: &Shared,
    view: &origin::Consumer,
    path: &Path,
    root: Option<PeerGroupId>,
) -> Result<(LinkId, broadcast::Consumer), Error> {
    let mut reads = FuturesUnordered::new();
    // The links read over now, and those whose read failed, to read again
    // once the links change, such as when a link's next session comes up, or
    // at `retry`.
    let (mut reading, mut failed) = (BTreeSet::new(), Vec::new());
    let (mut retry, mut pause): (Option<Instant>, _) = (None, REPROBE_PAUSE);
    let mut links = shared.state.lock().expect("poisoned").watch_links();
    loop {
        let sessions = shared
            .state
            .lock()
            .expect("poisoned")
            .relay_sessions_for(path, root);
        for (link, session) in sessions {
            if reading.insert(link) {
                let (view, path) = (view.clone(), path.clone());
                reads.push(async move {
                    let read = tokio::select! {
                        read = served_over(&session, &view, &path) => read.ok(),
                        _ = session.closed() => None,
                    };
                    (link, read)
                });
            }
        }
        tokio::select! {
            Some((link, read)) = reads.next() => match read {
                // The relay, or the root, may have changed while the read waited.
                Some(broadcast) if shared.state.lock().expect("poisoned").may_serve_under(link, path, root) => {
                    return Ok((link, broadcast));
                }
                _ => {
                    failed.push(link);
                    if retry.is_none() {
                        retry = Some(Instant::now() + pause);
                        pause = (pause * 2).min(MAX_REPROBE_PAUSE);
                    }
                }
            },
            Ok(()) = links.changed() => {
                for link in failed.drain(..) {
                    reading.remove(&link);
                }
                (retry, pause) = (None, REPROBE_PAUSE);
            }
            () = tokio::time::sleep_until(retry.unwrap_or_else(Instant::now)), if retry.is_some() => {
                debug!(%path, links = failed.len(), "reading again over the media relays whose read failed");
                for link in failed.drain(..) {
                    reading.remove(&link);
                }
                retry = None;
            }
            _ = shared.shutdown.cancelled() => return Err(e!(Error::ShutDown)),
        }
    }
}

/// Waits until `session`'s peer serves `path`, and returns the broadcast read over the session.
///
/// A route at the path in `view` is only a hint, since any link granted the
/// path can announce it. Only a track listing the peer answers over the
/// session shows that the peer serves it. Until then this probes again on
/// each route change at the path, at most once per [`REPROBE_PAUSE`], and
/// while a route covers the path, since a better-ranked route can hide the
/// peer's own, after a pause that doubles from [`REPROBE_PAUSE`] up to
/// [`MAX_REPROBE_PAUSE`]. Fails with [`moq_net::Error::Closed`] once the
/// route table closes.
pub(crate) async fn served_over(
    session: &moq_net::Session,
    view: &origin::Consumer,
    path: &Path,
) -> Result<broadcast::Consumer, moq_net::Error> {
    let mut routes = routes_under(view, path)?;
    let mut covered = false;
    // The last probe, the pause until the next while the path stays covered,
    // and a probe a route change asked for.
    let mut probed: Option<Instant> = None;
    let mut pause = REPROBE_PAUSE;
    let mut asked: Option<Instant> = None;
    loop {
        let periodic = probed.map_or_else(Instant::now, |probed| probed + pause);
        let wake = asked.or_else(|| covered.then_some(periodic));
        tokio::select! {
            event = routes.next() => {
                let event = event.ok_or(moq_net::Error::Closed)?;
                if event.announce.prefix != *path {
                    continue;
                }
                covered = live_route(&event).is_some();
                asked = covered.then(|| {
                    let earliest = probed.map_or_else(Instant::now, |probed| probed + REPROBE_PAUSE);
                    earliest.max(Instant::now())
                });
                pause = REPROBE_PAUSE;
                continue;
            }
            () = tokio::time::sleep_until(wake.unwrap_or_else(Instant::now)), if wake.is_some() => {}
        }
        asked = None;
        probed = Some(Instant::now());
        let broadcast = session.consume_broadcast(path.clone())?;
        if peer_serves(&broadcast).await? != Serves::No {
            return Ok(broadcast);
        }
        pause = (pause * 2).min(MAX_REPROBE_PAUSE);
        debug!(%path, next = ?pause, "a route covers the path, but the session's peer does not serve it yet");
    }
}

/// What the peer behind a broadcast answers about serving it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Serves {
    /// It listed the broadcast's tracks.
    Yes,
    /// It refused, or did not answer within [`REPROBE_PAUSE`].
    No,
    /// It cannot list tracks, so only the route speaks for it.
    Unlisted,
}

/// Asks the peer behind `broadcast` for its track listing.
async fn peer_serves(broadcast: &broadcast::Consumer) -> Result<Serves, moq_net::Error> {
    let mut tracks = broadcast.tracks()?;
    match tokio::time::timeout(REPROBE_PAUSE, tracks.next()).await {
        Ok(Ok(Some(_))) => Ok(Serves::Yes),
        Ok(Ok(None)) | Err(_) => Ok(Serves::No),
        // The peer does not publish the path, or does not serve it to this
        // node under the current grants, which a reauthorize may change.
        Ok(Err(moq_net::Error::Stream(
            moq_net::StreamError::NotFound | moq_net::StreamError::Unauthorized,
        ))) => Ok(Serves::No),
        // A peer that cannot list the broadcast, such as a media relay whose
        // copy comes from a moq-lite-06 publisher, gives no signal: the route
        // is all there is to go on, and reads still go to the peer alone.
        Ok(Err(moq_net::Error::Stream(moq_net::StreamError::NotSupported))) => Ok(Serves::Unlisted),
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

/// Resolves `path` for `read`, for a [`SubscribeBuilder`].
///
/// Fails with [`Error::NoRoute`] once the peer group whose root covers the
/// path changes while the read waits, and checks the root and the link that
/// answered under one lock before handing the broadcast out.
async fn subscribe(
    node: &Node,
    path: Path,
    read: Read,
    claim: Option<PathClaim>,
) -> Result<Subscription, Error> {
    let shared = &node.shared;
    if shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let weak = Arc::downgrade(shared);
    let (view, broadcast, link) = tokio::select! {
        resolved = resolve(node, &path, read) => resolved?,
        () = root_moves(&weak, &path, read.root) => {
            info!(%path, "the peer group covering the path changed while the read waited");
            return Err(e!(Error::NoRoute { path }));
        }
    };
    let stands = {
        let state = shared.state.lock().expect("poisoned");
        match link {
            Some(link) => state.may_serve_under(link, &path, read.root),
            None => state.root_at(&path) == read.root,
        }
    };
    if !stands {
        info!(%path, "the peer group covering the path, or the link that serves it, changed as the read resolved");
        return Err(e!(Error::NoRoute { path }));
    }
    Ok(Subscription::new(
        path, view, broadcast, read, link, claim, weak,
    ))
}

/// Returns the first broadcast at `path` for `read`, the view it came from, and the link it was read over, if one was.
async fn resolve(
    node: &Node,
    path: &Path,
    read: Read,
) -> Result<(origin::Consumer, broadcast::Consumer, Option<LinkId>), Error> {
    let shared = &node.shared;
    let path = path.clone();
    match read.mode {
        Mode::Table(publisher) => {
            if read.redial {
                debug!(%path, "a read that follows the route table never redials");
            }
            let table = shared.table.consume();
            let broadcast = from_table(node, &table, path, publisher).await?;
            Ok((table, broadcast, None))
        }
        Mode::Local => {
            let local = shared.table.consume().local();
            match local.request(&path, None).await {
                Ok(broadcast) => Ok((local, broadcast, None)),
                Err(_) => Err(e!(Error::NoRoute { path })),
            }
        }
        Mode::Sessions { peer, relays } => {
            let view = shared.table.consume();
            let (link, broadcast) =
                over_sessions(node, &view, &path, peer, relays, read.root).await?;
            debug!(%path, %link, "reading the path over a session");
            Ok((view, broadcast, Some(link)))
        }
    }
}

/// Resolves `path` in the route table, dialing `publisher`, for [`Mode::Table`].
async fn from_table(
    node: &Node,
    table: &origin::Consumer,
    path: Path,
    publisher: Option<EndpointId>,
) -> Result<broadcast::Consumer, Error> {
    // A route the table already knows answers at once.
    if let Ok(broadcast) = table.request(&path, None).await {
        debug!(%path, "resolved through an existing route");
        return Ok(broadcast);
    }

    let relays = node
        .shared
        .state
        .lock()
        .expect("poisoned")
        .has_relays_for(&path);
    let Some(peer) = publisher else {
        if !relays {
            return Err(e!(Error::NoRoute { path }));
        }
        debug!(%path, "waiting for a relay to route the path");
        let resolved = routed(table, &path).await;
        return outcome(path, resolved);
    };

    debug!(%path, peer = %peer.fmt_short(), relays, "dialing the publisher");
    let routed = {
        let (table, path) = (table.clone(), path.clone());
        async move { routed(&table, &path).await }
    };
    tokio::pin!(routed);
    let connected = tokio::select! {
        resolved = &mut routed => return outcome(path, resolved),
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
                resolved = &mut routed => return outcome(path, resolved),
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
    outcome(path, resolved)
}

/// Reads `path` over `peer`'s own session, or with `relays` over the session of a media relay that may serve it, for [`Mode::Sessions`].
///
/// The broadcast never comes from a route another link announced at the
/// path. With both, this reads over whichever serves first, and waits
/// [`RELAY_GRACE`] for a media relay if the peer cannot serve the path.
/// Fails with [`Error::NoRoute`] when neither may serve.
async fn over_sessions(
    node: &Node,
    view: &origin::Consumer,
    path: &Path,
    peer: Option<EndpointId>,
    relays: bool,
    root: Option<PeerGroupId>,
) -> Result<(LinkId, broadcast::Consumer), Error> {
    let shared = &node.shared;
    // A media relay attached later may still carry the read on once the
    // peer's sessions no longer serve it.
    let relays = relays && shared.state.lock().expect("poisoned").has_relays_for(path);
    let read_relayed = relayed(shared, view, path, root);
    let Some(peer) = peer else {
        if !relays {
            return Err(e!(Error::NoRoute { path: path.clone() }));
        }
        return read_relayed.await;
    };
    let read_direct = async {
        let session = node.connect(peer).await?;
        let (_, broadcast) = session.read(path).await?;
        Ok::<_, Error>((session.inner.link, broadcast))
    };
    if !relays {
        return read_direct.await;
    }
    tokio::pin!(read_relayed);
    tokio::select! {
        read = &mut read_relayed => read,
        read = read_direct => match read {
            Ok(read) => Ok(read),
            Err(err) => {
                info!(%path, error = %err, "the publisher cannot serve the path, waiting briefly for a media relay");
                tokio::time::timeout(RELAY_GRACE, read_relayed)
                    .await
                    .map_err(|_| err)?
            }
        },
    }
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

/// Returns the broadcast `resolved` holds, or why there is none.
fn outcome(
    path: Path,
    resolved: Result<broadcast::Consumer, moq_net::Error>,
) -> Result<broadcast::Consumer, Error> {
    match resolved {
        Ok(broadcast) => Ok(broadcast),
        Err(moq_net::Error::Closed) => Err(e!(Error::ShutDown)),
        Err(source) => Err(e!(Error::Unresolved { path, source })),
    }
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
            let task = tokio::spawn(follow(
                path,
                consumer,
                None,
                Weak::new(),
                current.clone(),
                ended.clone(),
            ));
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

    #[tokio::test(start_paused = true)]
    async fn a_cheaper_instance_taking_over_moves_the_subscription() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let first = route(&table, "cam", 5);
        let followed = Followed::start(&table, "cam").await;
        assert_eq!(followed.identity(), Some(first.identity()));

        let second = route(&table, "cam", 1);
        followed.moves_to(&second.identity()).await;
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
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

    #[tokio::test(start_paused = true)]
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

    #[tokio::test(start_paused = true)]
    async fn a_stable_route_yields_its_broadcast_once() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let _only = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam").await;
        let changes = followed.current.subscribe();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            !changes
                .has_changed()
                .expect("the follow task holds the sender")
        );
        assert!(!followed.ended.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn the_subscription_ends_once_nothing_serves_the_path() {
        let (table, _driver) = spawn_table(origin::Config::default());
        let only = route(&table, "cam", 1);
        let followed = Followed::start(&table, "cam").await;

        drop(only);
        followed.ends().await;
    }
}
