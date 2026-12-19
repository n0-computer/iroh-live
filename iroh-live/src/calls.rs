//! One-to-one calls between two nodes.
//!
//! Each node publishes one broadcast with its side of every call, such as its
//! camera and microphone. [`CallService`] publishes it as [`CALL`] at the
//! node's spot in its home area, `live/<its id>/call` by default, hidden from
//! every peer. To *ring* a peer, the node shows the side to that peer, sets
//! the peer's ring in the side's track for it ([`ring_track`]), and dials it.
//! The peer answers by ringing back and subscribing to the caller's side, and
//! the caller subscribes to the answerer's side in turn. Two peers that call
//! each other at the same moment end up with one [`Call`] on each side.
//!
//! While the service runs, it reads the side of each peer that holds a
//! session with the node, over that session only. The read is what lets the
//! peer announce its side into the node, and only such a read rings, so a
//! media relay cannot ring the node for anyone. Both nodes have to use the
//! same home area, since each looks for the other's side in its own.
//!
//! Each ring has its own epoch, so a peer that hangs up and calls again at
//! once rings again, while the ring this node hung up on does not.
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
    time::Duration,
};

use iroh::EndpointId;
use iroh_live_node::{
    Audience, BroadcastTicket, Grant, Node, Publication, Session, Subscription, ValueError,
    ValueWriter, Via, WeakPublication, json,
};
use moq_net::{
    Path, Prefix, Prefixes, StreamError, Timescale, broadcast,
    origin::{self, RouteKind},
    track,
};
use n0_error::{e, stack_error};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::{Watchable, Watcher};
use tokio::select;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// The broadcast name of a call side, as `irl call` and the Android demo use it.
pub const CALL: &str = "call";

/// The most bytes of JSON a ring may take, far above the 20 digits of an epoch.
const MAX_RING_SIZE: usize = 64;

/// The pause before a ring track refused a second time opens again, which each refusal after doubles up to [`MAX_REOPEN_PAUSE`].
const REOPEN_PAUSE: Duration = Duration::from_secs(1);

/// The longest pause before a refused ring track opens again.
const MAX_REOPEN_PAUSE: Duration = Duration::from_secs(30);

/// Returns the name of the track in a call side that holds its node's ring for `callee`.
///
/// The name is `rings/<callee id>`. The track holds the latest value as
/// JSON: the epoch of the ring, a random number that is new for every ring,
/// while the node rings `callee`, and `null` otherwise. A peer rings only
/// while its side's track for this node holds a number, so a side without one
/// never rings. A caller that writes the track itself reserves it with
/// [`reserve_unlisted_track`](broadcast::Producer::reserve_unlisted_track)
/// and writes it with [`ValueWriter::from_track`], so the side's listing
/// names no callee.
///
/// Unlisted hides only the name. Any peer shown the side may ask for the
/// track of an id it knows, and can tell when this node rang that peer. The
/// track holds only its newest value, but each value starts a group whose
/// start is a timestamp, so the reader learns when this node last rang,
/// answered or gave up on that peer, sees each later ring as it happens, and
/// may learn when the earlier ones started and ended. That lasts as long as
/// the peer has a call or a session with this node, since [`CallService`]
/// drops the track once it has neither.
#[must_use]
pub fn ring_track(callee: EndpointId) -> String {
    format!("rings/{callee}")
}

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
    /// A read always claims the side's path, so this happens only when the
    /// peer already holds as many claimed paths at this node as it may.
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
    /// Calls being placed, each with the epoch of its ring.
    pending: BTreeMap<EndpointId, u64>,
    /// The ring track of each peer this node rang or answered, which holds the peer's epoch while it is pending.
    ///
    /// Kept while the peer has a call with this node, pending or in progress,
    /// or an open session with it, so a callee's read never loses its track,
    /// and dropped after, so peers that come and go leave no track behind. A
    /// later ring makes the track again, and the callee reads the new one over
    /// a new session, since it reads only over a session and no media relay
    /// carries a side shown to single peers. The new track starts its groups
    /// at the moq clock's time, past those of the one before.
    rings: BTreeMap<EndpointId, ValueWriter<Option<u64>>>,
    /// Calls in progress.
    active: BTreeSet<EndpointId>,
    /// The epoch that each peer's side lists for this node, with the session the side is read over.
    offers: BTreeMap<EndpointId, (usize, Option<u64>)>,
    /// The epoch of each peer's ring that this node hung up on, which rings no more.
    ended: BTreeMap<EndpointId, u64>,
    /// Dials started by ringing a peer.
    dialing: BTreeMap<EndpointId, AbortOnDropHandle<()>>,
}

impl CallState {
    /// Returns the peers that ring, as [`CallService::ringing`] describes.
    fn ringing(&self) -> BTreeSet<EndpointId> {
        self.offers
            .iter()
            .filter_map(|(&peer, &(_, epoch))| Some((peer, epoch?)))
            .filter(|(peer, epoch)| {
                !self.pending.contains_key(peer)
                    && !self.active.contains(peer)
                    && self.ended.get(peer) != Some(epoch)
            })
            .map(|(peer, _)| peer)
            .collect()
    }

    /// Returns the epoch that `peer`'s side lists for this node.
    fn offer(&self, peer: EndpointId) -> Option<u64> {
        self.offers.get(&peer).and_then(|&(_, epoch)| epoch)
    }

    /// Drops `peer`'s ring track, unless the peer is `connected` or has a call with this node, pending or in progress.
    fn release_ring(&mut self, peer: EndpointId, connected: bool) {
        if connected || self.pending.contains_key(&peer) || self.active.contains(&peer) {
            return;
        }
        if self.rings.remove(&peer).is_some() {
            debug!(peer = %peer.fmt_short(), "dropped the ring track");
        }
    }

    /// Forgets the ring this node hung up on once `peer`'s side no longer lists it.
    fn forget_ended(&mut self, peer: EndpointId) {
        if self.ended.get(&peer).copied() != self.offer(peer) {
            self.ended.remove(&peer);
        }
    }
}

/// The shared state behind every clone of [`CallService`] and every [`Call`].
struct Inner {
    node: Node,
    /// Offers this node's side to a set of peers.
    ///
    /// Owns a clone of the side's [`Publication`], which keeps it published.
    offer_side: Box<dyn Fn(BTreeSet<EndpointId>) + Send + Sync>,
    /// The side's broadcast, to add a ring track to.
    broadcast: broadcast::Producer,
    /// The peers that ring, as [`CallState::ringing`] derives them.
    ringing: Watchable<BTreeSet<EndpointId>>,
    /// Cancelled once the service ends.
    closed: CancellationToken,
    state: Mutex<CallState>,
    /// Keeps the reads of the peers' sides alive for as long as the service is.
    task: OnceLock<AbortOnDropHandle<()>>,
}

impl Inner {
    /// Publishes the peers that ring this node, as `state` derives them.
    fn sync(&self, state: &CallState) {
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

    /// Sets the epoch that `peer`'s side lists for this node, as read over session `session`.
    ///
    /// Does nothing once that read ended, so a read cancelled as it reports leaves no ring.
    fn offered(&self, peer: EndpointId, session: usize, epoch: Option<u64>) {
        let mut state = self.lock();
        match state.offers.get_mut(&peer) {
            Some(offer) if offer.0 == session => offer.1 = epoch,
            _ => return,
        }
        state.forget_ended(peer);
        self.sync(&state);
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

    /// Writes `peer`'s ring to its track, after its call began, connected or ended.
    fn write_ring(&self, state: &CallState, peer: EndpointId) {
        let Some(track) = state.rings.get(&peer) else {
            return;
        };
        // Fails once the side closed, when no peer can read the track anyway.
        if let Err(err) = track.update(&state.pending.get(&peer).copied()) {
            debug!(peer = %peer.fmt_short(), error = %err, "could not write the ring");
        }
    }

    /// Takes `peer` out of the audience and the call bookkeeping, as a hang-up does.
    ///
    /// Takes `state` so the audience changes under the state lock. Call it
    /// once `peer` left [`CallState::active`], so its ring track can go.
    fn withdraw(&self, peer: EndpointId, state: &mut CallState) {
        if state.audience.remove(&peer) {
            (self.offer_side)(state.audience.clone());
        }
        state.pending.remove(&peer);
        self.write_ring(state, peer);
        state.release_ring(peer, self.session_with(peer).is_some());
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
    side: Publication<(broadcast::Producer, B)>,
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
    /// Publishes this node's side as [`CALL`] at its spot in its home area, and starts the service.
    ///
    /// The side is hidden from every peer until this node rings one. One side
    /// serves every call in turn, so a camera and a preview keep running
    /// between calls.
    ///
    /// Any peer the node's policy admits can ring it while the service runs.
    /// A node in the [media relay role](crate::NodeConfig::with_media_relay_role)
    /// receives no calls: it accepts no sessions, and reads no side over the
    /// sessions it dials, since its route table is often a cluster's shared
    /// origin.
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
        let side = node
            .publish(CALL)
            .audience(Audience::peers([]))
            .build_with(|broadcast| {
                Ok::<_, B::Error>((broadcast.clone(), B::try_from(broadcast.clone())?))
            })?;
        let offered = side.clone();
        let offer_side = move |peers| {
            if let Err(err) = offered.set_audience(Audience::Peers(peers)) {
                warn!(error = %err, "could not offer the call side");
            }
        };
        let inner = Arc::new(Inner {
            node: node.clone(),
            offer_side: Box::new(offer_side),
            broadcast: side.broadcast().0.clone(),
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
        &self.side.broadcast().1
    }

    /// Rings `peer`: shows it this node's side, and dials it if no session exists.
    ///
    /// Returns at once, and ringing a peer twice does nothing more. Does
    /// nothing once the service ended. Must run inside a Tokio runtime.
    fn ring(&self, peer: EndpointId) {
        // Under the state lock, as in `withdraw`, so a ring and a hang-up at
        // once cannot lose either audience.
        let mut state = self.inner.lock();
        if self.inner.closed.is_cancelled() {
            return;
        }
        if state.audience.insert(peer) {
            (self.inner.offer_side)(state.audience.clone());
        }
        // A closing session does not count, or a ring right after a hang-up
        // would skip the redial.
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
    /// A peer rings while its side holds a ring for this node, it is in no
    /// call with this node, and this node did not hang up on that ring. A
    /// peer leaves the set when it stops ringing, and when this node answers
    /// or calls it. [`Call::ended`] reports how a call in progress ends.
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

    /// Marks a call with `peer` as being placed, with a new ring.
    fn begin(&self, peer: EndpointId, must_ring: bool) -> Result<Pending, Error> {
        let mut state = self.inner.lock();
        // Checked under the lock, as the commit in `subscribe` is.
        if self.inner.closed.is_cancelled() {
            return Err(e!(Error::Closed));
        }
        if state.active.contains(&peer) || state.pending.contains_key(&peer) {
            return Err(e!(Error::AlreadyInCall { peer }));
        }
        if must_ring && !state.ringing().contains(&peer) {
            return Err(e!(Error::NotRinging { peer }));
        }
        // Random, so the epochs a callee sees tell it nothing about other rings.
        state.pending.insert(peer, rand::random());
        if let btree_map::Entry::Vacant(entry) = state.rings.entry(peer) {
            match ring_writer(&self.inner.broadcast, peer) {
                Ok(track) => {
                    entry.insert(track);
                }
                Err(err) => {
                    warn!(peer = %peer.fmt_short(), error = %err, "could not add the ring track")
                }
            }
        }
        self.inner.write_ring(&state, peer);
        self.inner.sync(&state);
        Ok(Pending {
            inner: self.inner.clone(),
            peer,
            connected: false,
        })
    }

    /// Subscribes to `peer`'s side, which the peer shows this node once it answers.
    ///
    /// Reads over a session with the peer only, since no media relay has a
    /// side shown to single peers. So a call that is not answered fails once
    /// the session ends.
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
        self.inner.write_ring(&state, peer);
        state.active.insert(peer);
        self.inner.sync(&state);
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
        self.inner.sync(&state);
        debug!(peer = %self.peer.fmt_short(), "call attempt dropped");
    }
}

/// A call in progress.
///
/// Dropping it, or [`hang_up`](Self::hang_up), ends the call.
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
        state.active.remove(&self.peer);
        self.inner.withdraw(self.peer, &mut state);
        // The peer's side may still list the ring this call answered.
        if let Some(epoch) = state.offer(self.peer) {
            state.ended.insert(self.peer, epoch);
        }
        self.inner.sync(&state);
        info!(peer = %self.peer.fmt_short(), "call ended");
    }
}

/// Lets the peers ring until the node shuts down or the call side is withdrawn, then ends the service.
///
/// Holds the service and the side weakly, so dropping every handle stops it.
async fn run(inner: Weak<Inner>, side: WeakPublication, node: Node) {
    select! {
        () = admit_sides(&node, &inner) => {}
        () = side.withdrawn() => {}
        () = node.closed() => {}
    }
    if let Some(inner) = inner.upgrade() {
        debug!(id = %node.id().fmt_short(), "calls closed");
        // Under the lock, so no call begins or connects once this returns.
        let _state = inner.lock();
        inner.closed.cancel();
    }
}

/// Reads the side of each peer with an open session, until the node shuts down.
///
/// A peer announces into a node only what the node reads from it or its
/// policy grants, so this read is what lets the peer, and only it, announce
/// its side. Each peer has one read on one of its sessions, which ends with
/// that session. A read that fails otherwise, such as on an expired grant,
/// starts again once its session's grant changes, or on another session.
///
/// It also drops the ring tracks of the peers that left, as
/// [`CallState::rings`] describes.
///
/// A node in the media relay role reads no side, since its route table is
/// often a cluster's shared origin, so no peer can ring it. It still drops
/// the ring tracks of the peers it called.
async fn admit_sides(node: &Node, inner: &Weak<Inner>) {
    let relay = node.is_media_relay_role();
    if relay {
        debug!("in the media relay role, so no peer can ring this node");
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
            // A failed read starts again only once its session's grant
            // changed, not on every change of the sessions.
            read.failed
                .get()
                .is_some_and(|grant| *grant == read.session.grant())
        });
        if let Some(inner) = inner.upgrade() {
            let connected: HashSet<EndpointId> = open.iter().map(Session::peer).collect();
            let mut state = inner.lock();
            let left: Vec<EndpointId> = state
                .rings
                .keys()
                .filter(|&peer| !connected.contains(peer))
                .copied()
                .collect();
            for peer in left {
                state.release_ring(peer, false);
            }
        }
        if !relay {
            for session in open {
                if let btree_map::Entry::Vacant(entry) = reads.entry(session.peer()) {
                    entry.insert(SideRead::spawn(node, session, inner));
                }
            }
        }
        if sessions.updated().await.is_err() {
            return;
        }
    }
}

/// The read of one peer's side in [`admit_sides`].
///
/// Holds the peer's entry in the offers from spawn to drop, so the rings it
/// reports end with it.
struct SideRead {
    session: Session,
    task: AbortOnDropHandle<()>,
    /// The session's grant once the read failed for a reason other than the session ending.
    failed: Arc<OnceLock<Grant>>,
    inner: Weak<Inner>,
}

impl SideRead {
    /// Starts reading the side of `session`'s peer over `session`.
    fn spawn(node: &Node, session: Session, inner: &Weak<Inner>) -> Self {
        let (peer, id) = (session.peer(), session.connection().stable_id());
        if let Some(inner) = inner.upgrade() {
            inner.lock().offers.insert(peer, (id, None));
        }
        let failed = Arc::new(OnceLock::new());
        let task = {
            let (node, session, failed) = (node.clone(), session.clone(), failed.clone());
            let inner = inner.clone();
            async move {
                let offer = |epoch| {
                    if let Some(inner) = inner.upgrade() {
                        inner.offered(peer, id, epoch);
                    }
                };
                let err = select! {
                    _ = session.closed() => return,
                    err = admit_side(&node, &session, &offer) => err,
                };
                if session.connection().close_reason().is_some() {
                    return;
                }
                debug!(peer = %peer.fmt_short(), error = %err, "the peer cannot ring this node");
                failed.set(session.grant()).ok();
            }
        };
        Self {
            session,
            task: AbortOnDropHandle::new(tokio::spawn(task)),
            failed,
            inner: inner.clone(),
        }
    }
}

impl Drop for SideRead {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let peer = self.session.peer();
        let mut state = inner.lock();
        let id = self.session.connection().stable_id();
        if state.offers.get(&peer).is_some_and(|offer| offer.0 == id) {
            state.offers.remove(&peer);
            state.forget_ended(peer);
            inner.sync(&state);
        }
    }
}

/// Reads the side of `session`'s peer over `session`, and reports the epoch it lists, until a read fails.
///
/// Each read waits until the peer announces its side and follows it until
/// the peer withdraws it. The next read starts as soon as the side's route
/// ends, while the previous one still holds its claim on the path, so a peer
/// that withdraws and announces its side again keeps the claim.
async fn admit_side(
    node: &Node,
    session: &Session,
    offer: &impl Fn(Option<u64>),
) -> iroh_live_node::Error {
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
        let side = &*held.insert(side);
        select! {
            () = side.closed() => {}
            () = route_ends(&mut routes, &path) => {}
            () = read_rings(side, node.id(), offer) => {}
        }
        offer(None);
    }
}

/// Reports the epoch that `side` holds for `me` in its [`ring_track`], until the track fails.
///
/// A peer that hides its side from this node and shows it again at once
/// cancels the track as unauthorized, though the side may never leave this
/// node. So a track cancelled that way opens again, at once the first time
/// and then less often until it yields a value, and any other failure, such
/// as a side without the track, ends the rings of this side.
async fn read_rings(side: &Subscription, me: EndpointId, offer: &impl Fn(Option<u64>)) {
    let mut config = json::snapshot::consumer::Config::default();
    config.max_size = Some(MAX_RING_SIZE);
    let mut pause = Duration::ZERO;
    while let Ok(mut ring) = side.value_track_with::<Option<u64>>(&ring_track(me), config.clone()) {
        let err = loop {
            match ring.latest().await {
                Ok(Some(ring)) => {
                    pause = Duration::ZERO;
                    offer(ring.value);
                }
                Ok(None) => break None,
                Err(err) => break Some(err),
            }
        };
        offer(None);
        let Some(err) = err else { break };
        debug!(path = %side.path(), error = %err, "the ring track failed");
        if !matches!(
            err.json(),
            json::Error::Net(moq_net::Error::Stream(StreamError::Unauthorized))
        ) {
            break;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).clamp(REOPEN_PAUSE, MAX_REOPEN_PAUSE);
    }
    std::future::pending().await
}

/// Adds the ring track for `callee` to `broadcast`, unlisted, so no other peer finds it.
///
/// Each value has a group of its own, which goes stale as soon as the next
/// one exists, so moq serves even a reader that asks for the oldest group
/// only the current value. The group starts still date the rings, as
/// [`ring_track`] says.
fn ring_writer(
    broadcast: &broadcast::Producer,
    callee: EndpointId,
) -> Result<ValueWriter<Option<u64>>, ValueError> {
    let info = track::Info::default()
        .with_timescale(Timescale::MILLI)
        .with_max_age(Duration::ZERO);
    let track = broadcast
        .reserve_unlisted_track(ring_track(callee))
        .ok_or(moq_net::Error::Duplicate)?
        .accept(info);
    ValueWriter::from_track(track, json::snapshot::Config::default().with_deltas(false))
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
