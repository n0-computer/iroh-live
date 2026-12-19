//! Subscriptions, and how they find a broadcast in the route table.
//!
//! The route table records which links can serve a broadcast at each path. A
//! link is a direct session with a peer, or an attached media relay. A
//! session writes what its peer announces into the table tagged
//! [`Link::Peer`](origin::Link::Peer), within the session's grant. A media
//! relay writes into it tagged [`Link::Upstream`](origin::Link::Upstream).
//! Every link is served the table's local view, which hides both tags, so a
//! route learned on one link is never offered on another. A route names the
//! link it came in on by its hop,
//! [`RouteInfo::peer_node`](origin::RouteInfo::peer_node).

use std::{
    collections::BTreeSet,
    future::IntoFuture,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use iroh::EndpointId;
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
    Error, LinkId, Node, ServingLink, Session, ValueReader,
    claim::PathClaim,
    node::Shared,
    publish::check_path,
    state::{LinkEntry, State},
};

/// The pause before the route table is asked again after a broadcast ends.
///
/// A replacement, such as the publisher's second session that announces the
/// path only once the first session ends, needs a moment to reach the table.
const REASK_PAUSE: Duration = Duration::from_millis(100);

/// How long a probe waits for an answer, and the shortest time between two probes.
///
/// A probe asks a peer over its session for the broadcast's track list. Only
/// an answer shows that the peer itself serves the path, since any link may
/// announce a route there.
const REPROBE_PAUSE: Duration = Duration::from_secs(1);

/// The shortest time between two redials of one route-table read.
const REDIAL_BACKOFF: Duration = Duration::from_secs(30);

/// The longest pause between two probes, reached while probes keep failing.
const MAX_REPROBE_PAUSE: Duration = Duration::from_secs(30);

/// How long a read waits for a trusted media relay after the publisher could not serve it.
const RELAY_GRACE: Duration = Duration::from_secs(5);

/// How long a read under a peer group's root waits for its site's ingress before it reads the owner.
const INGRESS_GRACE: Duration = Duration::from_secs(5);

/// Which carriers may bring a read's broadcast: the publisher's own sessions, media relays, or both.
///
/// Set with [`SubscribeBuilder::via`]. A read's publisher is the owner of the
/// spot that holds the path, such as `<id>` in `live/<id>/camera`, or the
/// peer [`SubscribeBuilder::from`] names outside every peer area. A media
/// relay serves a read with a publisher only where the node
/// [trusts](crate::MediaRelayConfig::with_trusted_prefix) it for the path,
/// and in a group's peer area only for a current member's path. A read
/// without a publisher may take any media relay, except in a peer area or
/// reserved prefix the node does not trust it for.
///
/// Every read has one of these outcomes:
///
/// - In a spot, `from(owner)` changes nothing, and `from(other)` fails with
///   [`Error::PublisherMismatch`].
/// - Inside a peer area but in no spot, such as at `live` or `live/x/cam`,
///   in a reserved prefix, or above a peer area, such as at `rooms` beside
///   `rooms/{group}/{peer}`, no peer publishes into this node, so a read
///   that names a publisher takes no media relay.
/// - With a publisher, [`Via::Direct`] reads over its sessions only,
///   [`Via::Relays`] over trusted media relays only, and [`Via::Any`] over
///   both.
/// - Without a publisher, [`Via::Any`] reads the route table and dials
///   nobody, [`Via::Relays`] reads any media relay, and [`Via::Direct`] fails
///   with [`Error::NoRoute`].
/// - In a group's peer area, such as `rooms/abc`, a path in no spot fails
///   with [`Error::NoRoute`].
/// - When this node is the publisher, [`Via::Direct`] and [`Via::Any`] read
///   the local publication, and [`Via::Relays`] reads a media relay's copy.
///
/// Only [`Via::Direct`] proves who published the broadcast. Over a media
/// relay you trust its operator to admit only the right publisher beneath
/// the prefixes you trust it for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Via {
    /// The publisher's own sessions and the media relays trusted for the path.
    ///
    /// In an ungrouped peer area, and without a publisher, the read follows
    /// the route table and moves to a new broadcast that replaces the old
    /// one, such as after the publisher restarts. Elsewhere it reads over
    /// sessions, and waits a few seconds for a trusted media relay if the
    /// publisher cannot serve the path. With
    /// [site forwarding](crate::site::PeerGroupOptions::with_site_forwarding)
    /// a read of a member reads over the site's ingress for the member
    /// first, and moves to it once there is one.
    #[default]
    Any,
    /// Only the publisher's own sessions with this node.
    ///
    /// When the serving session ends, the read moves to another open
    /// session with the publisher that serves the path.
    Direct,
    /// Only media relays trusted for the publisher's path, never the publisher itself.
    ///
    /// The read never dials the publisher, so the publisher does not learn
    /// this node's address from it. It fails with [`Error::NoRoute`] when no
    /// media relay may serve it.
    Relays,
}

/// A builder for a single subscription, from [`Node::subscribe`] or [`Node::subscribe_ticket`].
///
/// Awaiting the builder subscribes. By default the publisher is the peer
/// whose spot holds the path, such as `<id>` in `live/<id>/camera`, and
/// [`Via::Any`] lets the publisher or a media relay trusted for the path
/// serve the read.
///
/// # Examples
///
/// ```no_run
/// # async fn run(node: iroh_live_node::Node, peer: iroh::EndpointId)
/// # -> Result<(), iroh_live_node::Error> {
/// use iroh_live_node::Via;
///
/// let path = node.path_for(peer, "camera")?;
/// // Dials the owner the path names, or takes a media relay's route.
/// let any = node.subscribe(path.clone()).await?;
/// // Only from the publisher itself, never through a media relay.
/// let direct = node.subscribe(path).via(Via::Direct).await?;
/// // A path outside every peer area names its publisher with `from`.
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
    via: Via,
    redial: bool,
    /// The session the first read goes over, set by [`Self::over`].
    session: Option<Session>,
}

impl<'a> SubscribeBuilder<'a> {
    /// Returns a builder that resolves `path`.
    pub(crate) fn new(node: &'a Node, path: Result<Path, Error>) -> Self {
        Self {
            node,
            path,
            publisher: None,
            via: Via::Any,
            redial: false,
            session: None,
        }
    }

    /// Requires that `publisher` published the broadcast, and makes it the peer the read dials.
    ///
    /// In a spot the owner is the publisher, and naming another peer fails
    /// with [`Error::PublisherMismatch`]. Where the path lies neither in nor
    /// above a peer area or reserved prefix, such as `spaces/board`, the read
    /// goes over `publisher`'s sessions and the media relays trusted for the
    /// path only. In both cases `publisher` may publish the path and the paths
    /// beneath it into this node while the read lives, whatever the policy
    /// grants. [`Via`] lists the other outcomes.
    pub fn from(mut self, publisher: EndpointId) -> Self {
        self.publisher = Some(publisher);
        self
    }

    /// Sets which carriers may bring the broadcast, [`Via::Any`] by default.
    pub fn via(mut self, via: Via) -> Self {
        self.via = via;
        self
    }

    /// Reads over `session` only, and never dials.
    ///
    /// The session's peer is the publisher and the read is a [`Via::Direct`]
    /// read, so this replaces [`from`](Self::from) and [`via`](Self::via). The
    /// read waits until the peer serves the path, and fails with
    /// [`Error::NotAnnounced`] if `session` ends first. A session of another
    /// node fails the read with [`Error::NoRoute`].
    pub fn over(mut self, session: &Session) -> Self {
        self.session = Some(session.clone());
        self
    }

    /// Dials the publisher once when the broadcast is lost and no allowed carrier serves the path.
    ///
    /// The read then waits briefly for the publisher to serve again, and
    /// ends if it does not. Awaiting the builder fails with
    /// [`Error::CannotRedial`] on a read that never dials: one with
    /// [`Via::Relays`], one without a publisher, one [`over`](Self::over) a
    /// session, and one of this node's own path.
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
            let (owner, in_group_area, group) = {
                let state = shared.state.lock().expect("poisoned");
                let group = state.peer_group_at(&path).map(|(_, entry)| &entry.ended);
                (
                    state.owner_of(&path),
                    state.in_group_area(&path),
                    group.map_or_else(CancellationToken::new, CancellationToken::child_token),
                )
            };
            let (publisher, via) = match &self.session {
                Some(session) => {
                    if !Weak::ptr_eq(&session.inner.shared, &Arc::downgrade(shared)) {
                        return Err(e!(Error::NoRoute { path }));
                    }
                    (Some(session.peer()), Via::Direct)
                }
                None => (self.publisher.or(owner), self.via),
            };
            if let (Some(owner), Some(publisher)) = (owner, publisher)
                && owner != publisher
            {
                return Err(e!(Error::PublisherMismatch {
                    path,
                    owner,
                    publisher
                }));
            }
            // In an ungrouped spot the table holds only the owner, trusted
            // media relays and this node, so a read may follow it.
            let ungrouped_spot = owner.is_some() && !in_group_area;
            // Only `Via::Relays` drops the publisher: it claims and dials nothing.
            let mode = match (via, publisher) {
                (Via::Relays, Some(_)) => Mode::Sessions {
                    peer: None,
                    relays: Relays::Trusted,
                },
                (Via::Relays, None) if !in_group_area => Mode::Sessions {
                    peer: None,
                    relays: Relays::Any,
                },
                // A consuming media relay may announce this node's own paths
                // too, so they are read only from the local publication.
                (Via::Direct | Via::Any, Some(peer)) if peer == shared.id => Mode::Local,
                (Via::Direct, Some(peer)) => Mode::Sessions {
                    peer: Some(peer),
                    relays: Relays::None,
                },
                (Via::Any, Some(peer)) if ungrouped_spot => Mode::Table(Some(peer)),
                // `.from` and tickets outside peer areas, and every read in a
                // group's peer area.
                (Via::Any, Some(peer)) => Mode::Sessions {
                    peer: Some(peer),
                    relays: Relays::Trusted,
                },
                (Via::Any, None) if !in_group_area => Mode::Table(None),
                // A direct read without a publisher, or a path in a group's
                // peer area in no spot.
                (_, None) => return Err(e!(Error::NoRoute { path })),
            };
            // `Mode::Local` has no publisher either, so a read of this node's
            // own path cannot redial.
            if self.redial && (mode.publisher().is_none() || self.session.is_some()) {
                return Err(e!(Error::CannotRedial { path }));
            }
            let read = Read {
                mode,
                redial: self.redial,
                group,
            };
            // Claimed before the path appears, so the publisher may announce it.
            let claim = match mode.publisher() {
                Some(peer) => node.claim_path(peer, &path)?,
                None => None,
            };
            subscribe(&node, path, read, claim, self.session).await
        })
    }
}

/// A subscription to a path, and the broadcast that serves it now.
///
/// Created by awaiting a [`SubscribeBuilder`]. The subscription keeps
/// [`broadcast`](Self::broadcast) on what serves the path, and ends once
/// nothing it may read from does:
///
/// - A read that follows the route table, which is [`Via::Any`] in an
///   ungrouped peer area or without a publisher, moves between routes of the
///   same broadcast without a gap, and to a new broadcast that takes the path
///   over, such as after the publisher restarts.
/// - Every other read goes over one session at a time, moves only to another
///   session its [`Via`] allows, and ends once none of them serves the path.
///
/// A read made under a [peer group](crate::PeerGroup) ends at once when the
/// group ends or drops the member it reads. A read made before a group
/// covers its path ends once the group does not list its publisher, which
/// can happen as the group forms, since it starts with no members. A read
/// also ends at once when its media relay may no longer serve the path.
/// Stop reading when [`closed`](Self::closed) resolves: moq cannot close a
/// broadcast read over a session, so a broadcast taken earlier keeps
/// delivering until it is dropped.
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
#[debug("Subscription({}, over sessions {})", inner.path, matches!(inner.serving, Serving::Session(_)))]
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
    serving: Serving,
    shared: Weak<Shared>,
    /// The claim that lets the publisher announce the path to this node, until the read ends.
    ///
    /// The follow task holds it weakly and releases it as it ends.
    _claim: Arc<Mutex<Option<PathClaim>>>,
}

/// Where a [`Subscription`] finds the link that serves it.
enum Serving {
    /// A read over sessions: the link whose session it goes over now.
    Session(Arc<Mutex<LinkId>>),
    /// Any other read: the route serving the path, as the table announces it.
    Table(Box<Mutex<Routes>>),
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

    /// Returns the hop of the link that the serving route came in on.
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
/// A caller after `path` alone skips the routes beneath it.
pub(crate) fn routes_under(
    table: &origin::Consumer,
    path: &Path,
) -> Result<origin::Routes, moq_net::Error> {
    let prefix = path
        .as_str()
        .parse::<Prefix>()
        .map_err(|_| moq_net::StreamError::Unauthorized)?;
    Ok(table.scope("", &Prefixes::from(prefix))?.routes())
}

/// Which links may serve a read, decided once when the read starts.
#[derive(Debug, Clone)]
struct Read {
    mode: Mode,
    /// Whether to dial the publisher once when no session serves the path.
    redial: bool,
    /// A child of the token of the peer group that covered the path when the read started.
    ///
    /// Cancelled once that peer group ends, which ends the read at once.
    /// Never cancelled for a read made where no peer group lived.
    group: CancellationToken,
}

/// The media relays a read over sessions may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relays {
    /// None: the publisher's own sessions only.
    None,
    /// Those trusted for the read's path, for every read that names a publisher.
    Trusted,
    /// Any media relay the node reads from, only for a read without a publisher.
    Any,
}

/// The links a [`Read`] reads over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Follows the route table, and dials the publisher if one is known.
    ///
    /// Only for a read without a publisher outside groups' peer areas, and
    /// for a spot in an ungrouped peer area, where the table holds only the
    /// owner's, trusted media relays' and this node's routes.
    Table(Option<EndpointId>),
    /// This node's own publication.
    Local,
    /// Reads over one session at a time: `peer`'s own, or a media relay's that `relays` allows.
    Sessions {
        peer: Option<EndpointId>,
        relays: Relays,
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

    /// Returns the media relays the read may take.
    fn relays(self) -> Relays {
        match self {
            Self::Table(None) => Relays::Any,
            Self::Table(Some(_)) => Relays::Trusted,
            Self::Local => Relays::None,
            Self::Sessions { relays, .. } => relays,
        }
    }

    /// Reports whether the site's ingress for the path's owner may carry the read.
    fn ingress(self) -> bool {
        matches!(
            self,
            Self::Sessions {
                peer: Some(_),
                relays: Relays::Trusted
            }
        )
    }
}

impl Subscription {
    /// Creates a subscription to `path` that starts at `broadcast` and holds `claim` until it ends.
    ///
    /// With a `link`, `broadcast` was read over that link's session, and the
    /// subscription moves only to another session `read` allows. Without one,
    /// the subscription follows `origin`. Must run inside a Tokio runtime.
    fn new(
        path: Path,
        origin: origin::Consumer,
        broadcast: broadcast::Consumer,
        read: Read,
        link: Option<LinkId>,
        claim: Option<PathClaim>,
        shared: Weak<Shared>,
    ) -> Self {
        let current = watch::Sender::new(broadcast);
        let ended = CancellationToken::new();
        let serving = match link {
            Some(link) => Serving::Session(Arc::new(Mutex::new(link))),
            None => Serving::Table(Box::new(Mutex::new(Routes::new(&origin, &path)))),
        };
        let claim = Arc::new(Mutex::new(claim));
        let follow = {
            let (path, shared, current, ended) =
                (path.clone(), shared.clone(), current.clone(), ended.clone());
            let held = Arc::downgrade(&claim);
            let link = match &serving {
                Serving::Session(link) => Some(link.clone()),
                Serving::Table(_) => None,
            };
            async move {
                let group = read.group.clone();
                let reading = async {
                    match link {
                        Some(link) => {
                            let (path, current, ended) =
                                (path.clone(), current.clone(), ended.clone());
                            read_pinned(path, origin, read, shared, current, link, ended).await;
                        }
                        None => {
                            let (path, current, ended) =
                                (path.clone(), current.clone(), ended.clone());
                            follow(path, origin, read, shared, current, ended).await;
                        }
                    }
                };
                tokio::select! {
                    () = reading => {}
                    // Dropping `reading` cancels `ended` through its guard,
                    // and `end_now` then hands out a closed broadcast.
                    () = group.cancelled() => {
                        info!(%path, "the peer group of the path ended, ending the read");
                        end_now(&current, &ended);
                    }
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
                serving,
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
    /// A later call may return a newer broadcast, and returns a closed one
    /// once the subscription has ended. Drop the broadcast when the
    /// subscription [closes](Self::closed). For media,
    /// `iroh_live::media::SubscriptionExt::remote_broadcast` reads it as a
    /// `RemoteBroadcast` that adapts to the serving link.
    #[must_use]
    pub fn broadcast(&self) -> broadcast::Consumer {
        self.inner.current.borrow().clone()
    }

    /// Returns a stream of the serving broadcast: the current one, then each later one.
    ///
    /// Yields a broadcast whenever the subscription moves to another one,
    /// such as to another session or to a restarted publisher, and ends once
    /// the subscription [closes](Self::closed). Holding the stream keeps the
    /// subscription alive.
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
    /// The publisher writes it with
    /// [`PublishBuilder::build_value`](crate::PublishBuilder::build_value) or
    /// a [`ValueWriter`](crate::ValueWriter). A late reader gets the current
    /// value at once. The reader follows the subscription to a restarted
    /// publisher's broadcast, and ends once the subscription closes. For
    /// other limits, pass [`broadcast`](Self::broadcast)`().track(name)` to
    /// [`json::snapshot::Consumer::new`] with a config of its own.
    ///
    /// [`json::snapshot::Consumer::new`]: crate::json::snapshot::Consumer::new
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Moq`] when the broadcast has ended, or when a local
    /// broadcast has no track `name`. For a remote broadcast, a missing track
    /// fails the first read instead.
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
    /// Ask again rather than keep the session, since another link may take
    /// the subscription over. Returns `None` while a media relay serves it.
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
    /// Returns `None` before the table announces a route, for a publication
    /// of this node, and once the serving link is gone. For the iroh
    /// connection and its paths, use [`session`](Self::session).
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

    /// Returns the link serving the broadcast now: the session's for a read over sessions, or the best route's.
    fn serving<'a>(&self, state: &'a State) -> Option<(LinkId, &'a LinkEntry)> {
        let link = match &self.inner.serving {
            Serving::Session(link) => *link.lock().expect("poisoned"),
            Serving::Table(routes) => {
                let hop = routes.lock().expect("poisoned").hop()?;
                state.link_with_hop(hop)?
            }
        };
        Some((link, state.links.get(&link)?))
    }

    /// Waits until the subscription ends.
    ///
    /// [`Subscription`] lists when a read ends. Cancellation safe.
    pub async fn closed(&self) {
        self.inner.ended.cancelled().await;
    }
}

/// Keeps `current` on whatever serves `path` in `origin`, until nothing does.
///
/// moq moves between the routes of one publisher instance by itself, and
/// reports each new instance that takes the path over. Once the broadcast
/// ends, this asks the table again after [`REASK_PAUSE`], and ends if no
/// route serves the path.
async fn follow(
    path: Path,
    origin: origin::Consumer,
    read: Read,
    shared: Weak<Shared>,
    current: watch::Sender<broadcast::Consumer>,
    ended: CancellationToken,
) {
    let _ended = ended.drop_guard();
    let mut following = origin.follow(&path, None).ok();
    let mut redialed: Option<Instant> = None;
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
            taken = taken => match taken {
                // The cursor first yields what serves the path now, usually
                // the broadcast the read resolved. Another instance that takes
                // the path over is a change, and a live broadcast of the same
                // instance is not.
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
            _ => match redial_table(&shared, &origin, &path, &read, &mut redialed).await {
                Some(next) => {
                    current.send_replace(next);
                }
                None => return,
            },
        }
    }
}

/// Dials the publisher of a route-table read once, and waits for a route to serve `path`.
///
/// Only a read with [`SubscribeBuilder::redial`] redials, only when no
/// session with the publisher is open, and at most once per
/// [`REDIAL_BACKOFF`], so a media relay whose route comes and goes does not
/// make the node dial the publisher on every loss. A route-table read has a
/// publisher only when that peer owns the path, so the dial admits nothing
/// the table would not.
async fn redial_table(
    shared: &Weak<Shared>,
    origin: &origin::Consumer,
    path: &Path,
    read: &Read,
    redialed: &mut Option<Instant>,
) -> Option<broadcast::Consumer> {
    let Mode::Table(Some(peer)) = read.mode else {
        return None;
    };
    if !read.redial || redialed.is_some_and(|at| at.elapsed() < REDIAL_BACKOFF) {
        return None;
    }
    let shared = shared.upgrade()?;
    let open = shared
        .sessions
        .get()
        .into_iter()
        .any(|session| session.peer() == peer && !session.is_closing());
    if open {
        return None;
    }
    *redialed = Some(Instant::now());
    debug!(%path, peer = %peer.fmt_short(), "no route serves the path, redialing the publisher");
    if let Err(err) = shared.connect(peer.into(), Default::default()).await {
        debug!(peer = %peer.fmt_short(), error = %err, "the redial failed");
        return None;
    }
    drop(shared);
    match tokio::time::timeout(2 * REPROBE_PAUSE, routed(origin, path)).await {
        Ok(Ok(next)) if !next.is_closed() => Some(next),
        _ => None,
    }
}

/// Reports whether `next` is `serving` itself, or the same instance while `serving` is live.
fn same_broadcast(next: &broadcast::Consumer, serving: &broadcast::Consumer) -> bool {
    let identity = next.info().identity.as_ref();
    next.is_clone(serving)
        || (identity.is_some()
            && identity == serving.info().identity.as_ref()
            && !serving.is_closed())
}

/// What a [`read_pinned`] loop does after it wakes.
enum Wake {
    /// Looks for another session: the broadcast ended, or the link may no longer serve the path.
    NextSession,
    /// Ends the read at once, for the given reason.
    End(&'static str),
    /// Moves the read to the site's ingress for the path's owner, which serves it over this link.
    Ingress(EndpointId, LinkId, broadcast::Consumer),
    /// Probes the peer, to learn whether it still serves the path.
    Probe,
    /// Keeps reading.
    Nothing,
}

/// Decides under one lock whether `read` may still go over `link` at `path`.
///
/// The read ends at once when the media relay `link` may no longer serve the
/// path, and, where a peer group lives, when the member that `link` reads
/// from leaves it, since a search for another session would revive the read
/// if the member were listed again. A direct link that may no longer serve
/// the path, or a link that is gone, lets the read move to another session,
/// as does the site's ingress once the plan moves the owner, still a member,
/// off it.
fn check_link(shared: &Weak<Shared>, link: LinkId, path: &Path, read: &Read) -> Wake {
    let Some(shared) = shared.upgrade() else {
        return Wake::NextSession;
    };
    let state = shared.state.lock().expect("poisoned");
    if state.may_serve(link, path, read.mode.relays()) {
        return Wake::Nothing;
    }
    let owner = read.mode.publisher();
    match state.links.get(&link) {
        Some(entry) if entry.kind() == crate::LinkKind::Relay => {
            Wake::End("the media relay may no longer serve the path")
        }
        // Where a peer group lives, the read ends with the owner's own
        // session, or once the owner leaves. A site's ingress that the plan
        // moved off the owner falls through, so the read moves on.
        Some(entry)
            if state.peer_group_at(path).is_some_and(|(_, group)| {
                entry.peer().copied() == owner
                    || !owner.is_some_and(|owner| group.members.contains(&owner))
            }) =>
        {
            Wake::End("the member left the peer group")
        }
        // A removed relay link lands here too, which is harmless: removing it
        // closes its session first, which ends the broadcast anyway.
        _ => {
            debug!(%path, %link, "the link may no longer serve the path");
            Wake::NextSession
        }
    }
}

/// Ends a read over sessions, and replaces its broadcast with a closed one.
///
/// Cancels `ended` first, so [`Subscription::broadcasts`] ends without
/// yielding the closed broadcast.
fn end_now(current: &watch::Sender<broadcast::Consumer>, ended: &CancellationToken) {
    ended.cancel();
    let closed = broadcast::Info::new().produce();
    let consumer = closed.consume();
    closed.close();
    current.send_replace(consumer);
}

/// Keeps `current` and `link` on the session that serves `path`, until none does.
///
/// A broadcast read over a session stays open when the peer only stops
/// offering the path, so a route change at the path probes the peer, at most
/// once per [`REPROBE_PAUSE`]. A change of the links runs [`check_link`],
/// since moq aborts a direct session's broadcasts when its grant narrows but
/// nothing aborts a broadcast read over a media relay.
///
/// When the serving session stops serving, [`next_session`] looks for
/// another. While the site's plan names an ingress for the path's owner and
/// another link serves the read, it waits for that ingress and moves the
/// read to it. However the read ends, [`Subscription::broadcast`] then
/// returns a closed broadcast, since the one read last may still be open.
async fn read_pinned(
    path: Path,
    origin: origin::Consumer,
    read: Read,
    shared: Weak<Shared>,
    current: watch::Sender<broadcast::Consumer>,
    link: Arc<Mutex<LinkId>>,
    ended: CancellationToken,
) {
    let _ended = ended.clone().drop_guard();
    'read: {
        let Some(mut links) = shared
            .upgrade()
            .map(|shared| shared.state.lock().expect("poisoned").watch_links())
        else {
            break 'read;
        };
        let mut routes = routes_under(&origin, &path).ok();
        let mut noted_unlisted = false;
        // The ingress the read waits for, the last one that failed with when
        // to try it again, and the one the read last moved to with when.
        let mut to: Option<ToIngress> = None;
        let mut failed: Option<(EndpointId, Instant, Duration)> = None;
        let mut moved_to: Option<(EndpointId, Instant)> = None;
        'serving: loop {
            let serving = current.borrow().clone();
            let serving_link = *link.lock().expect("poisoned");
            let serving_peer = peer_of(&shared, serving_link);
            // Leaving an ingress soon after moving to it backs off from it, so
            // an ingress that serves and drops the path in turn cannot flap
            // the read.
            if let Some((ingress, since)) = moved_to
                && serving_peer != Some(ingress)
            {
                moved_to = None;
                failed = match since.elapsed() >= MAX_REPROBE_PAUSE {
                    true => None,
                    false => Some(next_failure(failed, ingress)),
                };
            }
            // A read over an ingress never had a session with the owner, so
            // it may dial the owner once.
            let over_ingress = serving_peer.is_some_and(|peer| Some(peer) != read.mode.publisher());
            // The read that found this broadcast asked the peer just now.
            let mut probed = Instant::now();
            let mut probe: Option<Instant> = None;
            // A grant may have changed between the read and the watch.
            let mut wake = check_link(&shared, serving_link, &path, &read);
            loop {
                match wake {
                    Wake::NextSession => break,
                    Wake::End(reason) => {
                        info!(%path, link = %serving_link, reason, "ending the read");
                        break 'read;
                    }
                    Wake::Ingress(ingress, next_link, next) => {
                        if matches!(check_link(&shared, next_link, &path, &read), Wake::Nothing) {
                            debug!(%path, from = %serving_link, to = %next_link, "the site's ingress serves the path, moving to it");
                            *link.lock().expect("poisoned") = next_link;
                            current.send_replace(next);
                            moved_to = Some((ingress, Instant::now()));
                            continue 'serving;
                        }
                        debug!(%path, link = %next_link, "the site's ingress may no longer serve the path");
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
                let wanted = wanted_ingress(&shared, serving_peer, &path, &read);
                if to.as_ref().map(|to| to.ingress) != wanted {
                    to = None;
                }
                let retry_at = match (wanted, failed) {
                    (Some(ingress), Some((last, at, _))) if last == ingress => Some(at),
                    _ => None,
                };
                if let Some(ingress) = wanted
                    && to.is_none()
                    && retry_at.is_none_or(|at| at <= Instant::now())
                {
                    debug!(%path, ingress = %ingress.fmt_short(), "waiting for the site's ingress to serve the path");
                    to = Some(ToIngress {
                        ingress,
                        found: Box::pin(through(shared.clone(), ingress, path.clone())),
                    });
                }
                let waiting = to.is_some();
                let moved = async {
                    match to.as_mut() {
                        Some(to) => (to.ingress, (&mut to.found).await),
                        None => std::future::pending().await,
                    }
                };
                let retry = retry_at.filter(|_| !waiting);
                let changed = async {
                    match routes.as_mut() {
                        Some(routes) => routes.next().await,
                        None => std::future::pending().await,
                    }
                };
                let due = probe.unwrap_or_else(Instant::now);
                wake = tokio::select! {
                    _ = serving.closed() => Wake::NextSession,
                    changed = links.changed() => match changed {
                        Ok(()) => check_link(&shared, serving_link, &path, &read),
                        Err(_) => Wake::NextSession,
                    },
                    (ingress, moved) = moved, if waiting => {
                        to = None;
                        match moved {
                            Ok((next_link, next)) => Wake::Ingress(ingress, next_link, next),
                            Err(err) => {
                                let failure = next_failure(failed, ingress);
                                debug!(%path, ingress = %ingress.fmt_short(), error = %err, next = ?failure.2, "the site's ingress cannot serve the path yet");
                                failed = Some(failure);
                                Wake::Nothing
                            }
                        }
                    },
                    () = tokio::time::sleep_until(retry.unwrap_or_else(Instant::now)), if retry.is_some() => Wake::Nothing,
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
            let dial = read.redial || over_ingress;
            let Some((next_link, next)) = next_session(&shared, &origin, &path, &read, dial).await
            else {
                break 'read;
            };
            // The link may have lost its right to serve the path while the next session was read.
            match check_link(&shared, next_link, &path, &read) {
                Wake::Nothing => {}
                Wake::End(reason) => {
                    info!(%path, link = %next_link, reason, "ending the read");
                    break 'read;
                }
                _ => {
                    debug!(%path, link = %next_link, "the next session may no longer serve the path");
                    break 'read;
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
    end_now(&current, &ended);
}

/// Finds another session that `read` allows and that serves `path`, and its broadcast.
///
/// Tries the site's ingress for the path's owner first, then an open
/// session with the publisher, then the sessions of media relays that may
/// serve the path. Last, with `dial` and no session with the publisher open,
/// it dials the publisher once. Each try has two [`REPROBE_PAUSE`]s to serve
/// the path.
async fn next_session(
    weak: &Weak<Shared>,
    view: &origin::Consumer,
    path: &Path,
    read: &Read,
    dial: bool,
) -> Option<(LinkId, broadcast::Consumer)> {
    let shared = weak.upgrade()?;
    let within = 2 * REPROBE_PAUSE;
    if let Some(ingress) = ingress_for(&shared, path, read)
        && let Ok(Ok(found)) =
            tokio::time::timeout(within, through(weak.clone(), ingress, path.clone())).await
    {
        return Some(found);
    }
    let open = read.mode.publisher().and_then(|peer| {
        shared
            .sessions
            .get()
            .into_iter()
            .find(|session| session.peer() == peer && !session.is_closing())
    });
    if let Some(session) = &open
        && let Ok(Ok(broadcast)) = tokio::time::timeout(within, session.read(path)).await
    {
        return Some((session.inner.link, broadcast));
    }
    let relays = read.mode.relays();
    if relays != Relays::None
        && let Ok(Ok(found)) =
            tokio::time::timeout(within, relayed(&shared, view, path, relays)).await
    {
        return Some(found);
    }
    let peer = read.mode.publisher().filter(|_| dial && open.is_none())?;
    debug!(peer = %peer.fmt_short(), "no session with the publisher is left, redialing");
    let session = match shared.connect(peer.into(), Default::default()).await {
        Ok(session) => session,
        Err(err) => {
            debug!(peer = %peer.fmt_short(), error = %err, "the redial failed");
            return None;
        }
    };
    match tokio::time::timeout(within, session.read(path)).await {
        Ok(Ok(broadcast)) => Some((session.inner.link, broadcast)),
        _ => None,
    }
}

/// A wait for the site's ingress to serve a read's path, while another link serves it.
struct ToIngress {
    ingress: EndpointId,
    found: BoxFuture<Result<(LinkId, broadcast::Consumer), Error>>,
}

/// Returns the peer of direct link `link`, or `None` for a media relay or a link that went.
fn peer_of(shared: &Weak<Shared>, link: LinkId) -> Option<EndpointId> {
    let shared = shared.upgrade()?;
    let state = shared.state.lock().expect("poisoned");
    state.links.get(&link)?.peer().copied()
}

/// Returns the site's ingress for `path`'s owner if `read` may move to it, unless `serving` is that ingress.
fn wanted_ingress(
    shared: &Weak<Shared>,
    serving: Option<EndpointId>,
    path: &Path,
    read: &Read,
) -> Option<EndpointId> {
    let ingress = ingress_for(&*shared.upgrade()?, path, read)?;
    (serving != Some(ingress)).then_some(ingress)
}

/// Returns the site's ingress for `path`'s owner, if `read` may read through it.
fn ingress_for(shared: &Shared, path: &Path, read: &Read) -> Option<EndpointId> {
    let state = shared.state.lock().expect("poisoned");
    read.mode
        .ingress()
        .then(|| state.site_ingress_for(path))
        .flatten()
}

/// Returns `ingress` with its next retry time and pause after it failed once more.
///
/// The pause doubles from [`REPROBE_PAUSE`] up to [`MAX_REPROBE_PAUSE`]
/// while the same ingress keeps failing.
fn next_failure(
    failed: Option<(EndpointId, Instant, Duration)>,
    ingress: EndpointId,
) -> (EndpointId, Instant, Duration) {
    let pause = match failed {
        Some((last, _, pause)) if last == ingress => (pause * 2).min(MAX_REPROBE_PAUSE),
        _ => REPROBE_PAUSE,
    };
    (ingress, Instant::now() + pause, pause)
}

/// Reads `path` over the session with `ingress`, the member of this node's site that pulls the path's owner, dialing it if needed.
///
/// The session's grant lets `ingress` publish the path only while this
/// node's plan names it, so a read the plan no longer backs fails with
/// [`Error::NotGranted`]. [`Session::read`] waits until the ingress serves
/// the path. Holds the node only while dialing.
async fn through(
    shared: Weak<Shared>,
    ingress: EndpointId,
    path: Path,
) -> Result<(LinkId, broadcast::Consumer), Error> {
    let session = match shared.upgrade() {
        Some(shared) => shared.connect(ingress.into(), Default::default()).await?,
        None => return Err(e!(Error::ShutDown)),
    };
    let broadcast = session.read(&path).await?;
    Ok((session.inner.link, broadcast))
}

/// Waits until a media relay that may serve `path` serves it, and returns its link and broadcast.
///
/// Reads over the session of each relay link that [`State::may_serve`]
/// allows, so a route that another link announced never answers. A media
/// relay may fail one read while its session stays up, so a failed link is
/// read again once the links change, or after a pause that doubles from
/// [`REPROBE_PAUSE`] up to [`MAX_REPROBE_PAUSE`].
///
/// Fails with [`Error::ShutDown`] once the node shuts down.
async fn relayed(
    shared: &Shared,
    view: &origin::Consumer,
    path: &Path,
    relays: Relays,
) -> Result<(LinkId, broadcast::Consumer), Error> {
    let mut reads = FuturesUnordered::new();
    // `reading` holds the links with a read under way or failed, `failed`
    // only the failed ones.
    let (mut reading, mut failed) = (BTreeSet::new(), Vec::new());
    let (mut retry, mut pause): (Option<Instant>, _) = (None, REPROBE_PAUSE);
    let mut links = shared.state.lock().expect("poisoned").watch_links();
    loop {
        let sessions = shared
            .state
            .lock()
            .expect("poisoned")
            .relay_sessions_for(path, relays);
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
                // The relay may have changed while the read waited.
                Some(broadcast) if shared.state.lock().expect("poisoned").may_serve(link, path, relays) => {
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
/// A route at the path is only a hint, since any link granted the path can
/// announce it, so each route change at the path starts a probe, at most once
/// per [`REPROBE_PAUSE`]. While a route covers the path, a probe also repeats
/// after a pause that doubles up to [`MAX_REPROBE_PAUSE`], since a
/// better-ranked route from another link can hide the peer's own.
///
/// Fails with [`moq_net::Error::Closed`] once the route table closes.
pub(crate) async fn served_over(
    session: &moq_net::Session,
    view: &origin::Consumer,
    path: &Path,
) -> Result<broadcast::Consumer, moq_net::Error> {
    let mut routes = routes_under(view, path)?;
    let mut covered = false;
    // The time of the last probe, the pause before the next one while a route
    // covers the path, and the time of a probe a route change asked for.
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

/// The answer to a probe: whether the peer behind a broadcast serves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Serves {
    /// The peer listed the broadcast's tracks.
    Yes,
    /// The peer refused, or did not answer within [`REPROBE_PAUSE`].
    No,
    /// The peer cannot list tracks, so only its route says that it serves the broadcast.
    Unlisted,
}

/// Probes the peer behind `broadcast` by asking for the broadcast's track list.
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
pub(crate) fn live_route(event: &RouteEvent) -> Option<&moq_net::announce::Announce> {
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
/// Fails with [`Error::NoRoute`] when the peer group the read was made under
/// ends while the read waits. Before it returns the subscription, it checks
/// under one lock that the answering link still may serve the path.
async fn subscribe(
    node: &Node,
    path: Path,
    read: Read,
    claim: Option<PathClaim>,
    session: Option<Session>,
) -> Result<Subscription, Error> {
    let shared = &node.shared;
    if shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let weak = Arc::downgrade(shared);
    let (view, broadcast, link) = tokio::select! {
        resolved = resolve(node, &path, &read, session) => resolved?,
        () = read.group.cancelled() => {
            info!(%path, "the peer group of the path ended while the read waited");
            return Err(e!(Error::NoRoute { path }));
        }
    };
    let stands = {
        let state = shared.state.lock().expect("poisoned");
        !read.group.is_cancelled()
            && link.is_none_or(|link| state.may_serve(link, &path, read.mode.relays()))
    };
    if !stands {
        info!(%path, "the peer group of the path, or the link that serves it, changed as the read resolved");
        return Err(e!(Error::NoRoute { path }));
    }
    Ok(Subscription::new(
        path, view, broadcast, read, link, claim, weak,
    ))
}

/// Returns the first broadcast at `path` for `read`, with its view and the link it came over.
///
/// The link is `None` unless the broadcast was read over a session. A
/// [`Mode::Sessions`] read with a publisher goes over `session` if given.
async fn resolve(
    node: &Node,
    path: &Path,
    read: &Read,
    session: Option<Session>,
) -> Result<(origin::Consumer, broadcast::Consumer, Option<LinkId>), Error> {
    let shared = &node.shared;
    let path = path.clone();
    match read.mode {
        Mode::Table(publisher) => {
            let table = shared.table.consume();
            let broadcast = from_table(node, &table, path, publisher, read.mode.relays()).await?;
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
                over_sessions(node, &view, &path, peer, relays, session).await?;
            debug!(%path, %link, "reading the path over a session");
            Ok((view, broadcast, Some(link)))
        }
    }
}

/// Resolves `path` in the route table, dialing `publisher`, for [`Mode::Table`].
///
/// Waits for a media relay to route the path only if one that `relays`
/// allows may serve it.
async fn from_table(
    node: &Node,
    table: &origin::Consumer,
    path: Path,
    publisher: Option<EndpointId>,
    relays: Relays,
) -> Result<broadcast::Consumer, Error> {
    if let Ok(broadcast) = table.request(&path, None).await {
        debug!(%path, "resolved through an existing route");
        return Ok(broadcast);
    }

    let relays = node
        .shared
        .state
        .lock()
        .expect("poisoned")
        .has_relays_for(&path, relays);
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

/// Reads `path` over `peer`'s session or a media relay's that `relays` allows, for [`Mode::Sessions`].
///
/// With a peer and trusted media relays, this first waits [`INGRESS_GRACE`]
/// for the site's ingress for `peer` if the plan names one. Then, with both
/// a peer and media relays, it reads over whichever session
/// serves first, and waits up to [`RELAY_GRACE`] for a media relay if the
/// peer cannot serve the path. Fails with [`Error::NoRoute`] when neither
/// may serve. With `session`, the peer's read goes over that session and
/// never dials.
async fn over_sessions(
    node: &Node,
    view: &origin::Consumer,
    path: &Path,
    peer: Option<EndpointId>,
    allowed: Relays,
    session: Option<Session>,
) -> Result<(LinkId, broadcast::Consumer), Error> {
    let shared = &node.shared;
    let ingress = match (peer, allowed, &session) {
        (Some(_), Relays::Trusted, None) => shared
            .state
            .lock()
            .expect("poisoned")
            .site_ingress_for(path),
        _ => None,
    };
    if let Some(ingress) = ingress {
        let read = through(Arc::downgrade(shared), ingress, path.clone());
        match tokio::time::timeout(INGRESS_GRACE, read).await {
            Ok(Ok(found)) => return Ok(found),
            Ok(Err(err)) => {
                info!(%path, ingress = %ingress.fmt_short(), error = %err, "the site's ingress cannot serve the path, reading the owner");
            }
            Err(_) => {
                info!(%path, ingress = %ingress.fmt_short(), "the site's ingress did not serve the path in time, reading the owner");
            }
        }
    }
    // Only a media relay attached now counts for the first broadcast. The
    // read's mode keeps its relays, so a media relay attached later may still
    // take the read over once the peer's sessions no longer serve it.
    let relays = allowed != Relays::None
        && shared
            .state
            .lock()
            .expect("poisoned")
            .has_relays_for(path, allowed);
    let read_relayed = relayed(shared, view, path, allowed);
    let Some(peer) = peer else {
        if !relays {
            return Err(e!(Error::NoRoute { path: path.clone() }));
        }
        return read_relayed.await;
    };
    let read_direct = async {
        let session = match session {
            Some(session) => session,
            None => node.connect(peer).await?,
        };
        let broadcast = session.read(path).await?;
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
            let read = Read {
                mode: Mode::Table(None),
                redial: false,
                group: CancellationToken::new(),
            };
            let task = tokio::spawn(follow(
                path,
                consumer,
                read,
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
