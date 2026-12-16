//! One-to-one calls between two nodes.
//!
//! Each node publishes one broadcast with its side of every call: its camera
//! and microphone, for example. [`CallService`] publishes it as [`CALL`] under the
//! node's path convention, at `live/<its id>/call` by default, and hides it
//! from every peer at first. To *ring* a peer, the node shows its side to
//! that peer and dials it. The peer sees the side appear and answers by
//! ringing back and subscribing to the caller's side, and the caller
//! subscribes to the answerer's side in turn. Two peers that call each other
//! at the same moment end up with one [`Call`] on each side.
//!
//! Only a side that arrives over a direct session with the caller rings. A
//! media relay could announce any path, so a path it announces never rings.
//! Both nodes have to use the same path convention, since each looks for the
//! other's side at the path its own convention names.
//!
//! A peer announces into a node only what the node reads from it, or what
//! the node's policy grants. So while the service runs, it reads the side of
//! each peer that holds a session with the node, which lets that peer, and
//! only it, announce its side, and nothing else. That read goes over the
//! session only, so it never dials, waits for the side, and ends with the
//! session. Once the service ends, no peer can ring the node. A node in the
//! media relay role reads no peer's side, so no peer can ring it.
//!
//! After a call ends, the peer rings this node again only once its side
//! disappears from this node and appears again. A side that stays visible
//! across the hang-up does not ring.
//!
//! ```no_run
//! use iroh_live::{Node, calls::CallService};
//! use moq_net::broadcast;
//!
//! # async fn run(node: Node, peer: iroh::EndpointId) -> Result<(), Box<dyn std::error::Error>> {
//! // Any peer the node admits can ring it while the service runs.
//! let calls: CallService<broadcast::Producer> = CallService::new(&node)?;
//!
//! // Place a call: ring, wait for the peer to answer, subscribe.
//! let call = tokio::time::timeout(std::time::Duration::from_secs(30), calls.call(peer)).await??;
//!
//! // Take the first call that rings.
//! let peer = calls.next_ring().await.ok_or("the call service ended")?;
//! let answered = calls.answer(peer).await?;
//! // Ends with the reason once the peer hangs up.
//! let reason = answered.ended().await;
//! # drop(reason);
//! # drop(call);
//! # Ok(())
//! # }
//! ```
//!
//! [`CallService::call`] and [`CallService::answer`] are cancellation safe: dropping the
//! future hangs up. [`Call::ended`] and [`CallService::closed`] lose nothing when
//! dropped.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet, btree_map},
    sync::{Arc, Mutex, MutexGuard, OnceLock, Weak},
};

use iroh::EndpointId;
use iroh_live_node::{
    Audience, BroadcastTicket, Grant, Node, Publication, Session, Subscription, Via,
    WeakPublication,
};
use moq_net::{
    Path, Prefix, Prefixes, broadcast,
    origin::{self, RouteEvent, RouteKind},
};
use n0_error::{e, stack_error};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::{Watchable, Watcher};
use tokio::select;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// The broadcast name of a call side, as `irl call` and the Android demo use it.
pub const CALL: &str = "call";

/// Why a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HangUpReason {
    /// The peer withdrew its side of the call.
    Withdrawn,
    /// The session with the peer ended.
    Lost,
}

/// An error from [`CallService`].
#[stack_error(derive, add_meta, from_sources)]
#[non_exhaustive]
pub enum Error {
    /// The peer is not calling this node.
    #[error("{peer} is not ringing")]
    NotRinging { peer: EndpointId },
    /// A call with the peer is in progress or being placed.
    #[error("already in a call with {peer}")]
    AlreadyInCall { peer: EndpointId },
    /// The peer's session ended before it offered its side of the call.
    #[error("{peer} did not answer")]
    NotAnswered { peer: EndpointId },
    /// This node does not let the peer publish its side into it.
    ///
    /// The peer's side, at `path`, is not the peer's own path under this
    /// node's path convention, so subscribing to it cannot allow the peer to
    /// publish there. A policy that grants the peer `path` fixes this.
    /// `publish_prefixes` lists where the peer may publish now.
    #[error(
        "this node does not let {} publish its call side at {path}",
        peer.fmt_short()
    )]
    NotGranted {
        peer: EndpointId,
        path: Path,
        publish_prefixes: moq_net::Prefixes,
    },
    /// The service ended, as [`CallService::closed`] reports, and places and answers no calls.
    #[error("the call service ended")]
    Closed,
    /// The node failed.
    #[error(transparent)]
    Node(iroh_live_node::Error),
}

/// What the call service keeps under one lock.
#[derive(Debug, Default)]
struct CallState {
    /// Who this node's side is offered to.
    audience: BTreeSet<EndpointId>,
    /// Peers whose side this node sees over a direct session with them.
    visible: BTreeSet<EndpointId>,
    /// Calls being placed.
    pending: BTreeSet<EndpointId>,
    /// Calls in progress.
    active: BTreeSet<EndpointId>,
    /// Peers that were hung up on, until they withdraw their side.
    ended: BTreeSet<EndpointId>,
    /// Dials started by ringing a peer.
    dialing: BTreeMap<EndpointId, AbortOnDropHandle<()>>,
}

impl CallState {
    /// Returns the peers that ring, as [`CallService::ringing`] describes.
    fn ringing(&self) -> BTreeSet<EndpointId> {
        self.visible
            .iter()
            .filter(|&peer| {
                !self.pending.contains(peer)
                    && !self.active.contains(peer)
                    && !self.ended.contains(peer)
            })
            .copied()
            .collect()
    }
}

/// The shared state behind every clone of [`CallService`] and every [`Call`].
struct Inner {
    node: Node,
    /// Offers this node's side to a set of peers.
    ///
    /// Owns a clone of the side's [`Publication`], which keeps it published.
    offer_side: Box<dyn Fn(BTreeSet<EndpointId>) + Send + Sync>,
    /// The peers that ring, as [`CallState::ringing`] derives them.
    ringing: Watchable<BTreeSet<EndpointId>>,
    /// Cancelled once the service ends.
    closed: CancellationToken,
    state: Mutex<CallState>,
    /// Keeps the announce watcher and the reads of the peers' sides alive for as long as the service is.
    task: OnceLock<AbortOnDropHandle<()>>,
}

impl Inner {
    /// Updates the ringing set from `state`.
    fn update_ringing(&self, state: &CallState) {
        let now = state.ringing();
        let before = self.ringing.get();
        if now == before {
            return;
        }
        for peer in now.difference(&before) {
            debug!(peer = %peer.fmt_short(), "ringing");
        }
        self.ringing.set(now).ok();
    }

    /// Returns the open session with `peer`, if there is one.
    fn session_with(&self, peer: EndpointId) -> Option<Session> {
        self.node
            .sessions()
            .get()
            .into_iter()
            .find(|session| session.peer() == peer)
            .filter(|session| session.connection().close_reason().is_none())
    }

    /// Returns why the call with `peer` ended, once its side is gone.
    fn hang_up_reason(&self, peer: EndpointId) -> HangUpReason {
        match self.session_with(peer) {
            Some(_) => HangUpReason::Withdrawn,
            None => HangUpReason::Lost,
        }
    }

    /// Locks the call state.
    fn lock(&self) -> MutexGuard<'_, CallState> {
        self.state.lock().expect("poisoned")
    }

    /// Takes `peer` out of the audience and the call bookkeeping, as a hang-up does.
    ///
    /// Takes `state` so the audience changes under the state lock.
    fn withdraw(&self, peer: EndpointId, state: &mut CallState) {
        if state.audience.remove(&peer) {
            (self.offer_side)(state.audience.clone());
        }
        state.pending.remove(&peer);
        state.dialing.remove(&peer);
    }
}

/// The call service of a node, with this node's side of every call.
///
/// The side stays published while any clone of the service or any [`Call`]
/// lives. Cheap to clone. The [module docs](self) explain how calls work.
///
/// # Examples
///
/// ```no_run
/// # async fn run(node: iroh_live::Node, peer: iroh::EndpointId)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use iroh_live::calls::CallService;
/// use moq_net::broadcast;
///
/// let calls: CallService<broadcast::Producer> = CallService::new(&node)?;
/// let call = calls.call(peer).await?;
/// // Fill `calls.side()` with tracks and read the peer's side from the call.
/// # drop(call);
/// # Ok(())
/// # }
/// ```
#[derive(derive_more::Debug)]
#[debug("CallService({})", inner.node.id().fmt_short())]
pub struct CallService<B> {
    inner: Arc<Inner>,
    side: Publication<B>,
}

impl<B> Clone for CallService<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            side: self.side.clone(),
        }
    }
}

impl<B> CallService<B> {
    /// Publishes this node's side as [`CALL`] under its path convention, and starts the service.
    ///
    /// The side is hidden from every peer until this node rings one. One side
    /// serves every call in turn, so a camera and a preview keep running
    /// between calls.
    ///
    /// Any peer the node's policy admits can ring it while the service runs:
    /// the service lets each peer with a session announce its side, as the
    /// [module docs](self) describe. A node in the
    /// [media relay role](crate::NodeConfig::with_media_relay_role) receives
    /// no calls: it accepts no sessions, and reads no side over the sessions
    /// it dials, since its route table is often a cluster's shared origin.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Node`] if the side is already published or `B`
    /// cannot be built.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn new(node: &Node) -> Result<Self, Error>
    where
        B: TryFrom<broadcast::Producer, Error: std::error::Error + Send + Sync + 'static>
            + Send
            + Sync
            + 'static,
    {
        let side: Publication<B> = node.publish(CALL).audience(Audience::peers([])).build()?;
        let offered = side.clone();
        let offer_side = move |peers| {
            if let Err(err) = offered.set_audience(Audience::Peers(peers)) {
                warn!(error = %err, "could not offer the call side");
            }
        };
        let inner = Arc::new(Inner {
            node: node.clone(),
            offer_side: Box::new(offer_side),
            ringing: Watchable::new(BTreeSet::new()),
            closed: CancellationToken::new(),
            state: Mutex::new(CallState::default()),
            task: OnceLock::new(),
        });
        // Holds the side and the service weakly, so neither outlives its handles.
        let task = tokio::spawn(run(Arc::downgrade(&inner), side.downgrade(), node.clone()));
        inner.task.set(AbortOnDropHandle::new(task)).ok();
        info!(id = %node.id().fmt_short(), path = %side.path(), "calls started");
        Ok(Self { inner, side })
    }

    /// Returns this node's side of every call, to fill with tracks.
    #[must_use]
    pub fn side(&self) -> &B {
        self.side.broadcast()
    }

    /// Rings `peer`: shows it this node's side, and dials it if no session exists.
    ///
    /// Returns at once, and ringing a peer twice does nothing more. The peer
    /// sees the side appear and can [`answer`](Self::answer). Does nothing
    /// once the service ended. Must run inside a Tokio runtime.
    fn ring(&self, peer: EndpointId) {
        // The audience changes under the state lock, as in `withdraw`, so a
        // ring and a hang-up at once cannot lose either update.
        let mut state = self.inner.lock();
        if self.inner.closed.is_cancelled() {
            return;
        }
        if state.audience.insert(peer) {
            (self.inner.offer_side)(state.audience.clone());
        }
        // A session that is closing does not count, or a ring right after a
        // hang-up would skip the redial.
        let connected = self.inner.session_with(peer).is_some();
        if connected || state.dialing.contains_key(&peer) {
            return;
        }
        let node = self.inner.node.clone();
        let inner = Arc::downgrade(&self.inner);
        let dial = tokio::spawn(async move {
            if let Err(err) = node.connect(peer).await {
                warn!(peer = %peer.fmt_short(), error = %err, "could not dial the peer to ring it");
            }
            if let Some(inner) = inner.upgrade() {
                inner.lock().dialing.remove(&peer);
            }
        });
        state.dialing.insert(peer, AbortOnDropHandle::new(dial));
    }

    /// Calls `peer`: rings it, waits until it answers, and subscribes to its side.
    ///
    /// Waits as long as the peer takes to answer, so bound it with a timeout.
    /// Dropping the future hangs up.
    ///
    /// # Errors
    ///
    /// Fails with:
    ///
    /// - [`Error::AlreadyInCall`] if a call with `peer` exists or is being placed.
    /// - [`Error::NotAnswered`] if the session with `peer` ends before it answers.
    /// - [`Error::NotGranted`] if this node does not let `peer` publish its side.
    /// - [`Error::Closed`] if the service ends before the call connects.
    /// - [`Error::Node`] if the node fails otherwise.
    pub async fn call(&self, peer: EndpointId) -> Result<Call, Error> {
        let pending = self.begin(peer, false)?;
        self.ring(peer);
        self.subscribe(pending, peer).await
    }

    /// Answers `peer`'s call: rings it back, and subscribes to its side.
    ///
    /// Dropping the future hangs up.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotRinging`] if `peer` is not calling, and as
    /// [`call`](Self::call) otherwise.
    pub async fn answer(&self, peer: EndpointId) -> Result<Call, Error> {
        let pending = self.begin(peer, true)?;
        self.ring(peer);
        self.subscribe(pending, peer).await
    }

    /// Returns the peers that ring this node now, as they change.
    ///
    /// A peer rings while this node sees its side, it is in no call with this
    /// node, and no call with it has ended since its side last appeared. A peer
    /// leaves the set when it hides its side before an answer, and when this
    /// node answers or calls it. [`Call::ended`] reports how a call in
    /// progress ends.
    #[must_use]
    pub fn ringing(&self) -> n0_watcher::Direct<BTreeSet<EndpointId>> {
        self.inner.ringing.watch()
    }

    /// Returns the ticket that a peer uses to call this node.
    ///
    /// It names this node's side. The caller passes the ticket's
    /// [`publisher`](BroadcastTicket::publisher) to [`call`](Self::call).
    #[must_use]
    pub fn ticket(&self) -> BroadcastTicket {
        self.side.ticket()
    }

    /// Waits until a peer rings, and returns it.
    ///
    /// Returns at once if a peer rings already. Returns `None` once the
    /// service ends. Cancellation safe.
    pub async fn next_ring(&self) -> Option<EndpointId> {
        let mut ringing = self.ringing();
        let first = async {
            loop {
                if let Some(peer) = ringing.get().first().copied() {
                    return Some(peer);
                }
                ringing.updated().await.ok()?;
            }
        };
        select! {
            peer = first => peer,
            () = self.closed() => None,
        }
    }

    /// Waits until the service ends, when the node shuts down or the call side is withdrawn.
    ///
    /// Cancellation safe.
    pub async fn closed(&self) {
        self.inner.closed.cancelled().await;
    }

    /// Marks a call with `peer` as being placed.
    fn begin(&self, peer: EndpointId, must_ring: bool) -> Result<Pending, Error> {
        let mut state = self.inner.lock();
        // Checked under the lock, as the commit in `subscribe` is.
        if self.inner.closed.is_cancelled() {
            return Err(e!(Error::Closed));
        }
        if state.active.contains(&peer) || state.pending.contains(&peer) {
            return Err(e!(Error::AlreadyInCall { peer }));
        }
        if must_ring && !state.ringing().contains(&peer) {
            return Err(e!(Error::NotRinging { peer }));
        }
        state.pending.insert(peer);
        self.inner.update_ringing(&state);
        Ok(Pending {
            inner: self.inner.clone(),
            peer,
            connected: false,
        })
    }

    /// Subscribes to `peer`'s side, which the peer shows this node once it answers.
    ///
    /// Reads only over a session with the peer. A peer shows its side only to
    /// the peers it rings, so no media relay has it. A call that is not
    /// answered thus fails once the session ends, and never waits for a media
    /// relay.
    async fn subscribe(&self, mut pending: Pending, peer: EndpointId) -> Result<Call, Error> {
        let path = self.inner.node.path_for(peer, CALL)?;
        let read = self.inner.node.subscribe(path).via(Via::Direct);
        let subscription = select! {
            biased;
            () = self.inner.closed.cancelled() => return Err(e!(Error::Closed)),
            result = read => result,
        };
        let subscription = subscription.map_err(|err| match err {
            iroh_live_node::Error::NotAnnounced { .. } => e!(Error::NotAnswered { peer }),
            iroh_live_node::Error::NotGranted {
                path,
                peer,
                publish_prefixes,
                ..
            } => e!(Error::NotGranted {
                peer,
                path,
                publish_prefixes
            }),
            err => Error::from(err),
        })?;
        let mut state = self.inner.lock();
        // The service may have ended since the read resolved. Dropping
        // `pending` then withdraws the ring.
        if self.inner.closed.is_cancelled() {
            return Err(e!(Error::Closed));
        }
        state.pending.remove(&peer);
        state.active.insert(peer);
        self.inner.update_ringing(&state);
        pending.connected = true;
        info!(peer = %peer.fmt_short(), "call connected");
        Ok(Call {
            inner: self.inner.clone(),
            peer,
            subscription,
        })
    }
}

/// A call being placed.
///
/// Dropping it before the call connects hangs up.
struct Pending {
    inner: Arc<Inner>,
    peer: EndpointId,
    /// Set once the call connects, so the drop does not hang up.
    connected: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.connected {
            return;
        }
        let mut state = self.inner.lock();
        self.inner.withdraw(self.peer, &mut state);
        self.inner.update_ringing(&state);
        debug!(peer = %self.peer.fmt_short(), "call attempt dropped");
    }
}

/// A call in progress.
///
/// Dropping it, or [`hang_up`](Self::hang_up), ends the call. The
/// [module docs](self) explain when the peer can ring again.
#[derive(derive_more::Debug)]
#[must_use = "dropping a `Call` hangs up"]
#[debug("Call({})", peer.fmt_short())]
pub struct Call {
    inner: Arc<Inner>,
    peer: EndpointId,
    subscription: Subscription,
}

impl Call {
    /// Returns the peer on the other side.
    #[must_use]
    pub fn peer(&self) -> EndpointId {
        self.peer
    }

    /// Returns the subscription to the peer's side.
    #[must_use]
    pub fn subscription(&self) -> &Subscription {
        &self.subscription
    }

    /// Ends the call.
    pub fn hang_up(self) {}

    /// Waits until the call ends, and returns why.
    ///
    /// Cancellation safe.
    pub async fn ended(&self) -> HangUpReason {
        // The subscription reports the end, not its broadcast. A broadcast read
        // over the session stays open when the peer only withdraws its side.
        let mut sessions = self.inner.node.sessions();
        // The node may list the session only after the subscribe returns, so
        // look it up on every pass.
        loop {
            match self.inner.session_with(self.peer) {
                Some(session) => {
                    return select! {
                        _ = session.closed() => HangUpReason::Lost,
                        () = self.subscription.closed() => self.inner.hang_up_reason(self.peer),
                    };
                }
                None => select! {
                    () = self.subscription.closed() => return HangUpReason::Lost,
                    updated = sessions.updated() => if updated.is_err() {
                        return HangUpReason::Lost;
                    },
                },
            }
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        self.inner.withdraw(self.peer, &mut state);
        state.active.remove(&self.peer);
        if state.visible.contains(&self.peer) {
            state.ended.insert(self.peer);
        }
        self.inner.update_ringing(&state);
        info!(peer = %self.peer.fmt_short(), "call ended");
    }
}

/// Watches for rings and lets the peers ring, until the node or the call side ends.
async fn run(inner: Weak<Inner>, side: WeakPublication, node: Node) {
    let rings = watch_rings(inner, side);
    tokio::pin!(rings);
    select! {
        () = &mut rings => return,
        () = admit_sides(node) => {}
    }
    // The node shut down, which ends the ring watch as well.
    rings.await;
}

/// Lets each peer with an open session announce its side into the node, until the node shuts down.
///
/// A peer announces into a node only what the node reads from it or its
/// policy grants. So for each peer this keeps one read of the peer's side
/// running on one of its sessions, which lets the peer announce exactly that
/// path. The read ends with its session. A read that fails otherwise, such
/// as on an expired grant, is tried again on a later change of the sessions
/// once its session's grant changed, or once that session ends, on another
/// session with the peer. So the
/// reads are bounded by the sessions, and each peer holds one claimed path
/// for them.
///
/// A node in the media relay role reads no side, since its route table is
/// often a cluster's shared origin, so no peer can ring it.
async fn admit_sides(node: Node) {
    if node.is_media_relay_role() {
        debug!("in the media relay role, so no peer can ring this node");
        node.closed().await;
        return;
    }
    let mut sessions = node.sessions();
    let mut reads: BTreeMap<EndpointId, SideRead> = BTreeMap::new();
    loop {
        let open: Vec<Session> = sessions
            .get()
            .into_iter()
            .filter(|session| session.connection().close_reason().is_none())
            .collect();
        let open_ids: HashSet<usize> = open
            .iter()
            .map(|session| session.connection().stable_id())
            .collect();
        reads.retain(|_, read| {
            if !open_ids.contains(&read.session.connection().stable_id()) {
                return false;
            }
            if !read.task.is_finished() {
                return true;
            }
            // A failed read is tried again only once its session's grant
            // changed, not on every change of the sessions.
            read.failed
                .get()
                .is_some_and(|grant| *grant == read.session.grant())
        });
        for session in open {
            if let btree_map::Entry::Vacant(entry) = reads.entry(session.peer()) {
                entry.insert(SideRead::spawn(&node, session));
            }
        }
        if sessions.updated().await.is_err() {
            return;
        }
    }
}

/// The read of one peer's side in [`admit_sides`].
struct SideRead {
    session: Session,
    task: AbortOnDropHandle<()>,
    /// The session's grant once the read failed for a reason other than the session ending.
    failed: Arc<OnceLock<Grant>>,
}

impl SideRead {
    /// Starts reading the side of `session`'s peer over `session`.
    fn spawn(node: &Node, session: Session) -> Self {
        let failed = Arc::new(OnceLock::new());
        let task = {
            let (node, session, failed) = (node.clone(), session.clone(), failed.clone());
            async move {
                let err = select! {
                    _ = session.closed() => return,
                    err = admit_side(&node, &session) => err,
                };
                if session.connection().close_reason().is_some() {
                    return;
                }
                debug!(peer = %session.peer().fmt_short(), error = %err, "the peer cannot ring this node");
                failed.set(session.grant()).ok();
            }
        };
        Self {
            session,
            task: AbortOnDropHandle::new(tokio::spawn(task)),
            failed,
        }
    }
}

/// Reads the side of `session`'s peer over `session`, so the peer may announce it, until a read fails.
///
/// The read waits until the peer announces its side, follows it until the
/// peer withdraws it, and then waits for the next one. It goes over
/// `session` only, so it never dials. The next read starts as soon as the
/// route of the side ends, while the previous one still holds its claim on
/// the path, so a peer that withdraws and announces its side again keeps
/// the claim and does not widen and narrow its sessions each time.
async fn admit_side(node: &Node, session: &Session) -> iroh_live_node::Error {
    let path = match node.path_for(session.peer(), CALL) {
        Ok(path) => path,
        Err(err) => return err,
    };
    let mut routes = path
        .as_str()
        .parse::<Prefix>()
        .ok()
        .and_then(|prefix| node.route_table().scope("", &Prefixes::from(prefix)).ok())
        .map(|table| table.routes());
    let mut held: Option<Subscription> = None;
    loop {
        let side = match node.subscribe(path.clone()).over(session).await {
            Ok(side) => side,
            Err(err) => return err,
        };
        // Drops the previous read only now that the next one is set up.
        let side = held.insert(side);
        select! {
            () = side.closed() => {}
            () = route_ends(&mut routes, &path) => {}
        }
    }
}

/// Waits until the route serving `path` ends, or forever without `routes`.
async fn route_ends(routes: &mut Option<origin::Routes>, path: &Path) {
    if let Some(routes) = routes {
        while let Some(event) = routes.next().await {
            if event.announce.prefix == *path
                && matches!(event.kind, RouteKind::End | RouteKind::Offline)
            {
                return;
            }
        }
    }
    std::future::pending().await
}

/// Watches the route table for rings, until the node or the call side ends.
///
/// Holds the service and the side weakly, so dropping every handle stops it.
async fn watch_rings(inner: Weak<Inner>, side: WeakPublication) {
    let Some(strong) = inner.upgrade() else {
        return;
    };
    let node = strong.node.clone();
    drop(strong);
    let paths = node.paths();
    let local_id = node.id();
    // A route that no session reaches stays in the table as unavailable, so
    // a side counts only while a route serves it.
    let mut routes = node.route_table().routes();
    let node_closed = node.closed();
    tokio::pin!(node_closed);
    let withdrawn = side.withdrawn();
    tokio::pin!(withdrawn);
    loop {
        let event = select! {
            event = routes.next() => match event {
                Some(event) => event,
                None => break,
            },
            () = &mut node_closed => break,
            () = &mut withdrawn => break,
        };
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let RouteEvent { kind, announce, .. } = &event;
        let present = match kind {
            RouteKind::Start | RouteKind::Update | RouteKind::Restart => announce.route.available(),
            RouteKind::End | RouteKind::Offline => false,
            _ => continue,
        };
        // Only the peer's own session announcing its side rings. A media relay
        // may announce any path, so its route never rings.
        let from = announce
            .route
            .peer_node()
            .and_then(|hop| node.direct_peer(hop));
        // A peer's side is exactly the path the convention gives the peer for
        // `CALL`. That path need not end in `call`.
        let Some(peer) = paths.owner_of(announce.prefix.as_str()) else {
            continue;
        };
        if paths.path_for(peer, CALL).ok().as_ref() != Some(&announce.prefix) {
            continue;
        }
        if peer == local_id {
            continue;
        }
        let present = present && from == Some(peer);
        let mut state = inner.lock();
        let changed = match present {
            true => state.visible.insert(peer),
            false => state.visible.remove(&peer),
        };
        if changed {
            state.ended.remove(&peer);
        }
        inner.update_ringing(&state);
    }
    if let Some(inner) = inner.upgrade() {
        debug!(id = %local_id.fmt_short(), "calls closed");
        // Under the lock, so no call begins or connects once this returns.
        let _state = inner.lock();
        inner.closed.cancel();
    }
}
