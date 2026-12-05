//! The actor that runs a node's sessions and dials.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime},
};

use iroh::{EndpointAddr, EndpointId};
use moq_net::origin;
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tracing::{Instrument, debug, error, info, info_span, warn};

use crate::{
    ConnectOptions, Direction, Error, LinkId, Session,
    admission::decide,
    handshake::{Hop, SessionParts, dial_session},
    link::{self, LatestSample},
    node::Shared,
    policy::{Authorization, Event, PeerRequest, Rejection},
    reauth::Reauth,
    session::SessionInner,
    state::{Authorized, LinkEntry, LinkRole, SessionKind},
};

/// The result of one re-decide: the session's link, and the decision.
type Redecided = (LinkId, Result<Authorization, Rejection>);

/// A dial in flight: the peer, the session kind, and the token it presents.
///
/// Only connects for the same kind that present the same token share a
/// dial, since the peer decides each session on the token it presents.
type DialKey = (EndpointId, SessionKind, Option<String>);

/// How long [`Node::shutdown`](crate::Node::shutdown) gives a session to tell its peer it is closing.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// What the node asks of its actor.
pub(crate) enum ActorMessage {
    Connect {
        peer: EndpointAddr,
        /// Asks for a forwarder session with [`ConnectOptions::forwarder`].
        options: ConnectOptions,
        reply: oneshot::Sender<Result<Session, Error>>,
    },
    /// Dials a session of one ticket subscription's own, whose peer's announcements enter `origin`.
    ConnectTicket {
        peer: EndpointAddr,
        options: ConnectOptions,
        origin: origin::Producer,
        reply: oneshot::Sender<Result<Session, Error>>,
    },
    Register {
        parts: Box<SessionParts>,
        reply: oneshot::Sender<Session>,
    },
}

/// The task that runs the node's sessions and dials, and coalesces connects.
pub(crate) struct Actor {
    shared: Arc<Shared>,
    /// Every live session per peer, oldest first.
    ///
    /// A simultaneous dial leaves two. `connect` hands out the first, and only
    /// the first announces into the route table. The second takes over both
    /// when the first ends.
    peers: HashMap<EndpointId, Vec<Session>>,
    sessions: JoinSet<moq_net::Error>,
    /// What each session task runs, so a task that panics is still cleaned up.
    session_ids: HashMap<tokio::task::Id, (LinkId, EndpointId)>,
    /// The callers waiting on each dial in flight.
    pending: HashMap<DialKey, Vec<oneshot::Sender<Result<Session, Error>>>>,
    dials: JoinSet<Result<SessionParts, Error>>,
    dial_ids: HashMap<tokio::task::Id, DialKey>,
    /// The caller waiting on each dial for a ticket, which no other connect shares.
    ticket_dials: HashMap<tokio::task::Id, oneshot::Sender<Result<Session, Error>>>,
    /// When each session is decided again.
    reauth: Reauth,
    /// The re-decides in flight.
    decisions: JoinSet<Redecided>,
    /// The link each re-decide task decides, so a task that panics still finishes.
    decision_ids: HashMap<tokio::task::Id, LinkId>,
    /// Waits, for each dialed session that presented a token, until the peer judged it.
    ///
    /// Yields the session's link, and whether the peer accepted the token.
    judged: JoinSet<(LinkId, bool)>,
}

impl Drop for Actor {
    fn drop(&mut self) {
        self.finish();
    }
}

impl Actor {
    /// Creates an actor for the node `shared`.
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            peers: HashMap::new(),
            sessions: JoinSet::new(),
            session_ids: HashMap::new(),
            pending: HashMap::new(),
            dials: JoinSet::new(),
            dial_ids: HashMap::new(),
            ticket_dials: HashMap::new(),
            reauth: Reauth::default(),
            decisions: JoinSet::new(),
            decision_ids: HashMap::new(),
            judged: JoinSet::new(),
        }
    }

    /// Runs the actor until the node shuts down or every handle to it drops.
    pub(crate) async fn run(mut self, mut inbox: mpsc::Receiver<ActorMessage>) {
        let shutdown = self.shared.shutdown.clone();
        loop {
            let deadline = self.reauth.next_deadline();
            tokio::select! {
                () = shutdown.cancelled() => {
                    info!(sessions = self.sessions.len(), "shutting down");
                    break;
                }
                () = self.shared.reauth_notify.notified() => self.take_reauth_requests(),
                () = sleep_until(deadline) => self.deadline_passed(),
                Some(decided) = self.decisions.join_next_with_id(), if !self.decisions.is_empty() => {
                    self.redecided(decided);
                }
                Some(Ok((link, accepted))) = self.judged.join_next(), if !self.judged.is_empty() => {
                    self.token_judged(link, accepted);
                }
                message = inbox.recv() => match message {
                    Some(message) => self.handle(message),
                    None => break,
                },
                Some(ended) = self.sessions.join_next_with_id(), if !self.sessions.is_empty() => {
                    let (id, result) = match ended {
                        Ok((id, err)) => (id, Ok(err)),
                        Err(err) => (err.id(), Err(err)),
                    };
                    self.session_ended(id, result);
                }
                Some(dialed) = self.dials.join_next_with_id(), if !self.dials.is_empty() => {
                    match dialed {
                        Ok((id, result)) => self.dialed(id, result),
                        Err(err) => {
                            let id = err.id();
                            error!(error = %err, "dial task failed");
                            let failure = e!(Error::Transport {
                                source: moq_transport_iroh::Error::connect(err)
                            });
                            self.dialed(id, Err(failure));
                        }
                    }
                }
            }
            self.start_decisions();
        }
        self.drain().await;
        // The rest happens in `Drop`, which also runs if this task panics.
    }

    /// Tears the node's state down and reports the shutdown done.
    ///
    /// Runs from `Drop`, so [`Node::shutdown`](crate::Node::shutdown) returns even if the actor
    /// panicked.
    fn finish(&mut self) {
        // A panic may have poisoned the lock. Do not panic again while
        // unwinding.
        if let Ok(mut state) = self.shared.state.lock() {
            state.closed = true;
            state.clear_publications();
            state.links.clear();
        }
        self.shared.sessions.set(Vec::new()).ok();
        // Anyone still waiting on a dial learns it will not come.
        for (_, replies) in self.pending.drain() {
            for reply in replies {
                reply.send(Err(e!(Error::ShutDown))).ok();
            }
        }
        for (_, reply) in self.ticket_dials.drain() {
            reply.send(Err(e!(Error::ShutDown))).ok();
        }
        self.shared.done.set(true).ok();
    }

    /// Waits up to [`SHUTDOWN_GRACE`] for every session to flush its close.
    ///
    /// Aborting the tasks at once would leave peers to notice by timing out.
    async fn drain(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let drained = tokio::time::timeout(SHUTDOWN_GRACE, async {
            while self.sessions.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            warn!(
                remaining = self.sessions.len(),
                grace = ?SHUTDOWN_GRACE,
                "sessions did not close in time, aborting them",
            );
        }
    }

    /// Dispatches one request from the node's handles.
    fn handle(&mut self, message: ActorMessage) {
        match message {
            ActorMessage::Connect {
                peer,
                options,
                reply,
            } => self.connect(peer, options, reply),
            ActorMessage::ConnectTicket {
                peer,
                options,
                origin,
                reply,
            } => self.connect_ticket(peer, options, origin, reply),
            ActorMessage::Register { parts, reply } => {
                reply.send(self.register(*parts)).ok();
            }
        }
    }

    /// Answers a connect from a live session of its kind with the peer, or dials one.
    ///
    /// The session is a forwarder session with [`ConnectOptions::forwarder`],
    /// a plain one otherwise. Callers that ask with the same token while a
    /// dial is in flight wait on that dial. A token no live session presented
    /// is dialed with, and once the peer accepted it, the new session
    /// replaces the sessions of its kind this node dialed without a token or
    /// with another token, so an application rotates its token by connecting
    /// with the new one. Only a dial in flight with another token fails a
    /// connect, with [`Error::TokenConflict`]: the two would race to replace
    /// each other.
    fn connect(
        &mut self,
        peer: EndpointAddr,
        options: ConnectOptions,
        reply: oneshot::Sender<Result<Session, Error>>,
    ) {
        let id = peer.id;
        let kind = SessionKind::dialed(&options);
        if self.shared.shutdown.is_cancelled() {
            reply.send(Err(e!(Error::ShutDown))).ok();
            return;
        }
        let token = options
            .token
            .as_ref()
            .map(|token| token.as_str().to_owned());
        if let Some(session) = self.compatible_session(&id, kind, &token) {
            reply.send(Ok(session)).ok();
            return;
        }
        if let Some(token) = &token {
            if self.other_token(&id, token) {
                info!(peer = %id.fmt_short(), "a dial to the peer presents another token");
                reply.send(Err(e!(Error::TokenConflict { peer: id }))).ok();
                return;
            }
            if self.peers.contains_key(&id) {
                debug!(peer = %id.fmt_short(), "no live session presented the token, dialing one that does");
            }
        }
        let key = (id, kind, token);
        let waiting = self.pending.entry(key.clone()).or_default();
        waiting.push(reply);
        if waiting.len() > 1 {
            return;
        }
        info!(peer = %id.fmt_short(), ?kind, "dialing");
        let handle = self.dials.spawn(
            dial_session(self.shared.clone(), peer, options, None)
                .instrument(info_span!("dial", peer = %id.fmt_short(), ?kind)),
        );
        self.dial_ids.insert(handle.id(), key);
    }

    /// Dials a session for one ticket subscription, whose peer's announcements enter `origin`.
    ///
    /// The session is the ticket's alone: no other connect shares the dial or
    /// gets the session, it announces nothing into the route table, and the
    /// token it presents leaves the other sessions with the peer as they are.
    /// A ticket comes from whoever shared it, so its token must not decide
    /// what the node's own sessions with the peer may do.
    fn connect_ticket(
        &mut self,
        peer: EndpointAddr,
        options: ConnectOptions,
        origin: origin::Producer,
        reply: oneshot::Sender<Result<Session, Error>>,
    ) {
        if self.shared.shutdown.is_cancelled() {
            reply.send(Err(e!(Error::ShutDown))).ok();
            return;
        }
        let id = peer.id;
        info!(peer = %id.fmt_short(), "dialing for a ticket");
        let handle = self.dials.spawn(
            dial_session(self.shared.clone(), peer, options, Some(origin))
                .instrument(info_span!("dial", peer = %id.fmt_short(), ticket = true)),
        );
        self.ticket_dials.insert(handle.id(), reply);
    }

    /// Reports whether a dial in flight with `peer` presents a token other than `token`.
    ///
    /// A live session with another token is no conflict: the new token's
    /// session replaces it once the peer accepts the new token.
    fn other_token(&self, peer: &EndpointId, token: &str) -> bool {
        self.pending.keys().any(|(waiting, _, presented)| {
            waiting == peer
                && presented
                    .as_deref()
                    .is_some_and(|presented| presented != token)
        })
    }

    /// Applies the peer's judgement of the token the session on `link` presented.
    ///
    /// An accepted token makes the session the one that announces for the
    /// peer, and closes the sessions this node dialed without a token or
    /// with another one. Their subscriptions move to the new session.
    /// Sessions the peer opened, and a ticket's sessions, stay.
    fn token_judged(&mut self, link: LinkId, accepted: bool) {
        let Some(session) = self.session(link).filter(|session| !session.is_closing()) else {
            return;
        };
        if !accepted {
            debug!(%link, "the peer did not accept the session's token");
            return;
        }
        let peer = session.inner.peer;
        info!(peer = %peer.fmt_short(), %link, "the peer accepted the token, replacing the sessions without it");
        let (presented, kind) = (session.inner.presented.clone(), session.inner.kind);
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .token_accepted(link);
        for session in self.peers.get(&peer).into_iter().flatten() {
            let inner = &session.inner;
            if inner.link != link
                && inner.kind == kind
                && inner.direction == Direction::Dialed
                && inner.ticket_origin.is_none()
                && inner.presented != presented
                && !session.is_closing()
            {
                debug!(peer = %peer.fmt_short(), link = %inner.link, "replacing the session with one that presents the token");
                session.close(moq_net::Error::Cancel);
            }
        }
    }

    /// Returns the oldest live session of `kind` with `peer` that answers a connect presenting `token`.
    ///
    /// A connect without a token takes any session of its kind but a
    /// ticket's. One with a token takes only a session this node dialed
    /// presenting it, never a ticket's. A plain connect never gets a
    /// forwarder session: on one the peer withholds `Peers` publications, or
    /// this node lands the routes apart. A session stays listed until its
    /// task ends, a little after its connection, so the front of the list
    /// can be on its way out.
    fn compatible_session(
        &self,
        peer: &EndpointId,
        kind: SessionKind,
        token: &Option<String>,
    ) -> Option<Session> {
        self.peers.get(peer).and_then(|sessions| {
            sessions
                .iter()
                .find(|session| {
                    session.inner.kind == kind
                        && !session.is_closing()
                        && session.inner.ticket_origin.is_none()
                        && (token.is_none() || session.inner.presented == *token)
                })
                .cloned()
        })
    }

    /// Registers the session a dial produced, or fails the callers waiting on it.
    fn dialed(&mut self, id: tokio::task::Id, result: Result<SessionParts, Error>) {
        if let Some(reply) = self.ticket_dials.remove(&id) {
            let result = result.map(|parts| self.register(parts));
            if let Err(err) = &result {
                info!(error = %err, "dial for a ticket failed");
            }
            // Nothing else uses the session of a subscribe that gave up.
            if let Err(Ok(session)) = reply.send(result) {
                session.close(moq_net::Error::Cancel);
            }
            return;
        }
        let Some(key) = self.dial_ids.remove(&id) else {
            return;
        };
        let (peer, kind) = (key.0, key.1);
        match result {
            Ok(parts) => {
                info!(peer = %peer.fmt_short(), ?kind, "connected");
                let presented = parts.presented.is_some();
                let session = self.register(parts);
                if presented {
                    self.judged.spawn(judged(session));
                }
            }
            Err(err) => {
                info!(peer = %peer.fmt_short(), ?kind, error = %err, "dial failed");
                for reply in self.pending.remove(&key).into_iter().flatten() {
                    reply.send(Err(err.clone())).ok();
                }
            }
        }
    }

    /// Takes the re-decides the application asked for.
    fn take_reauth_requests(&mut self) {
        let requests = std::mem::take(&mut *self.shared.reauth_requests.lock().expect("poisoned"));
        if requests.all {
            debug!(
                peers = self.peers.len(),
                "deciding every session again, as asked"
            );
            self.reauth.request_all();
        }
        for peer in requests.peers {
            for session in self.peers.get(&peer).into_iter().flatten() {
                if self.reauth.request(&session.inner.link) {
                    debug!(peer = %peer.fmt_short(), link = %session.inner.link, "deciding the session again, as asked");
                }
            }
        }
    }

    /// Takes the rights of the sessions whose authorization expired, and asks the policy again.
    fn deadline_passed(&mut self) {
        let expired = self.reauth.expire(tokio::time::Instant::now().into_std());
        if expired.is_empty() {
            return;
        }
        let mut state = self.shared.state.lock().expect("poisoned");
        for link in expired {
            info!(%link, "the session's authorization expired, narrowing it until the policy decides again");
            state.lapse(link);
        }
    }

    /// Returns the session on `link`, if it is still listed.
    fn session(&self, link: LinkId) -> Option<&Session> {
        self.peers
            .values()
            .flatten()
            .find(|session| session.inner.link == link)
    }

    /// Starts the re-decides that wait, as far as the concurrency limit allows.
    ///
    /// Each session is decided again with the request it opened with, so a
    /// token it presented is verified again.
    fn start_decisions(&mut self) {
        while let Some(link) = self.reauth.start() {
            let Some(session) = self.session(link) else {
                self.reauth.finish(&link);
                continue;
            };
            let inner = &session.inner;
            let request = PeerRequest::new(inner.peer, inner.request.clone(), Event::Reauthorize)
                .with_direction(inner.direction);
            let span = info_span!("redecide", peer = %inner.peer.fmt_short(), %link);
            let shared = self.shared.clone();
            let handle = self
                .decisions
                .spawn(async move { (link, decide(&shared, &request).await) }.instrument(span));
            self.decision_ids.insert(handle.id(), link);
        }
    }

    /// Applies a finished re-decide to its session.
    ///
    /// An authorization replaces the session's. A rejection takes the
    /// session's rights at once and closes it with the rejection's code. A
    /// decision that timed out or found a full queue keeps the session's
    /// authorization and runs again later.
    fn redecided(&mut self, decided: Result<(tokio::task::Id, Redecided), tokio::task::JoinError>) {
        let (link, decision) = match decided {
            Ok((id, decided)) => {
                self.decision_ids.remove(&id);
                decided
            }
            Err(err) => {
                let Some(link) = self.decision_ids.remove(&err.id()) else {
                    return;
                };
                error!(%link, error = %err, "re-decide task failed, rejecting the session");
                (link, Err(Rejection::new("the policy failed")))
            }
        };
        if !self.reauth.finish(&link) {
            debug!(%link, "the session ended before its decision");
            return;
        }
        if let Err(rejection) = &decision
            && undecided(rejection)
        {
            let wait = self
                .reauth
                .retry(&link, tokio::time::Instant::now().into_std());
            warn!(
                %link,
                reason = rejection.reason(),
                ?wait,
                "the policy did not decide, keeping the session's authorization and asking again later",
            );
            return;
        }
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .decided(link, decision.as_ref().ok().cloned());
        match decision {
            Ok(authorization) => {
                debug!(
                    %link,
                    grant = ?authorization.grant,
                    expires = ?authorization.expires,
                    "the policy decided again",
                );
                self.reauth.decided(
                    &link,
                    &authorization,
                    tokio::time::Instant::now().into_std(),
                    SystemTime::now(),
                );
            }
            Err(rejection) => {
                info!(
                    %link,
                    reason = rejection.reason(),
                    code = %rejection.code(),
                    "the policy rejected the session, closing it",
                );
                // The state took the session's rights already, so it keeps
                // nothing while it closes.
                self.reauth.remove(&link);
                if let Some(session) = self.session(link) {
                    session.close(rejection.code().clone());
                }
            }
        }
    }

    /// Starts running an established session and makes it reachable.
    fn register(&mut self, parts: SessionParts) -> Session {
        let (session, driver) = self.add_link(parts);
        self.add_peer_session(&session);
        let inner = &session.inner;
        info!(
            peer = %inner.peer.fmt_short(),
            link = %inner.link,
            direction = ?inner.direction,
            kind = ?inner.kind,
            "session started",
        );
        self.spawn_session(session.clone(), driver);
        session
    }

    /// Adds an established session's link to the node's state.
    ///
    /// Returns the session and the driver that runs it.
    fn add_link(&mut self, parts: SessionParts) -> (Session, moq_net::Driver) {
        let SessionParts {
            peer,
            kind,
            connection,
            direction,
            authorization,
            reauthorized,
            request,
            presented,
            ticket_origin,
            moq,
            driver,
            auth,
        } = parts;
        let ticket = ticket_origin.is_some();
        let latest_sample = LatestSample::default();
        let hop = Hop::of(&peer);
        let mut state = self.shared.state.lock().expect("poisoned");
        let link = LinkId(state.next_id());
        let session = Session {
            inner: Arc::new(SessionInner {
                link,
                peer,
                kind,
                direction,
                request,
                presented,
                ticket_origin,
                connection,
                moq,
                hop,
                latest_sample: latest_sample.clone(),
                shared: Arc::downgrade(&self.shared),
                closing: Default::default(),
            }),
        };
        // A reauthorize that came while the policy decided may have taken
        // rights the decision still grants, so the session holds nothing
        // until it is decided again.
        let stale = state.reauthorized != reauthorized;
        state.add_link(
            link,
            LinkEntry {
                role: LinkRole::Direct {
                    peer,
                    kind,
                    authorized: (!stale).then(|| Authorized::new(authorization.clone())),
                    accepted_token: false,
                    ticket,
                },
                hop,
                auth,
                latest_sample,
            },
        );
        drop(state);
        self.reauth.register(link);
        if stale {
            debug!(peer = %peer.fmt_short(), %link, "a reauthorize came while the session was decided, deciding it again");
            self.reauth.request(&link);
        } else {
            self.reauth.decided(
                &link,
                &authorization,
                tokio::time::Instant::now().into_std(),
                SystemTime::now(),
            );
        }
        (session, driver)
    }

    /// Adds a session to its peer's, and answers the connects to the peer it serves.
    ///
    /// A connect that presents a token another session did not present keeps
    /// waiting on its own dial.
    fn add_peer_session(&mut self, session: &Session) {
        let (peer, kind) = (session.inner.peer, session.inner.kind);
        // Two peers that dial each other at once end up with two sessions
        // each. Both stay: the two sides see the collision at different
        // instants, so either may already have handed out the other's second.
        // Only the first announces into the route table, as the state grants
        // the second nothing to announce until the first is removed.
        let sessions = self.peers.entry(peer).or_default();
        if !sessions.is_empty() {
            debug!(peer = %peer.fmt_short(), "simultaneous connect, serving the first session");
        }
        sessions.push(session.clone());
        self.publish_sessions();
        let waiting: Vec<DialKey> = self
            .pending
            .keys()
            .filter(|(waiting, waiting_kind, _)| *waiting == peer && *waiting_kind == kind)
            .cloned()
            .collect();
        for key in waiting {
            let Some(serving) = self.compatible_session(&peer, kind, &key.2) else {
                continue;
            };
            for reply in self.pending.remove(&key).into_iter().flatten() {
                reply.send(Ok(serving.clone())).ok();
            }
        }
    }

    /// Spawns the task that runs `session` until it ends or the node shuts down.
    fn spawn_session(&mut self, session: Session, driver: moq_net::Driver) {
        let SessionInner {
            link,
            peer,
            ref connection,
            ref moq,
            ref latest_sample,
            ..
        } = *session.inner;
        let monitor = link::monitor_direct(
            moq.clone(),
            connection.clone(),
            latest_sample.clone(),
            link::SharedSampler::default(),
        );
        let moq = moq.clone();
        let cancel = self.shared.shutdown.child_token();
        let handle = self.sessions.spawn(
            async move {
                let _monitor = AbortOnDropHandle::new(tokio::spawn(monitor));
                let run = moq_net::time::run(driver);
                tokio::pin!(run);
                let ended = tokio::select! {
                    () = cancel.cancelled() => None,
                    err = &mut run => Some(err),
                };
                // A shutdown still runs the driver, so it can flush the close.
                let err = match ended {
                    Some(err) => err,
                    None => {
                        moq.abort(moq_net::Error::Cancel);
                        run.await
                    }
                };
                drop(session);
                err
            }
            .instrument(info_span!("session", peer = %peer.fmt_short(), %link)),
        );
        self.session_ids.insert(handle.id(), (link, peer));
    }

    /// Cleans up after a session task ends, or panics.
    fn session_ended(
        &mut self,
        id: tokio::task::Id,
        result: Result<moq_net::Error, tokio::task::JoinError>,
    ) {
        let Some((link, peer)) = self.session_ids.remove(&id) else {
            return;
        };
        match result {
            Ok(moq_net::Error::Closed | moq_net::Error::Cancel) => {
                info!(peer = %peer.fmt_short(), %link, "session closed");
            }
            Ok(err) => info!(peer = %peer.fmt_short(), %link, error = %err, "session ended"),
            Err(err) => {
                error!(peer = %peer.fmt_short(), %link, error = %err, "session task failed")
            }
        }
        if let Some(sessions) = self.peers.get_mut(&peer) {
            sessions.retain(|session| session.inner.link != link);
            if sessions.is_empty() {
                self.peers.remove(&peer);
            }
        }
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .remove_link(link);
        self.reauth.remove(&link);
        self.publish_sessions();
    }

    /// Publishes the current sessions to the watchers of [`Node::sessions`](crate::Node::sessions).
    fn publish_sessions(&self) {
        let sessions: Vec<Session> = self.peers.values().flatten().cloned().collect();
        self.shared.sessions.set(sessions).ok();
    }
}

/// Reports whether a re-decide's `rejection` only means the policy could not decide now.
///
/// A timeout and a full queue say nothing about the peer, so the session
/// keeps its authorization and is asked again. An expiry still narrows it on
/// time.
fn undecided(rejection: &Rejection) -> bool {
    matches!(
        rejection.code(),
        moq_net::Error::Timeout | moq_net::Error::TooManyRequests
    )
}

/// Waits until the peer judged the token `session` presented, and returns its link and whether the peer accepted it.
///
/// moq-lite-06 starts a dialed session before the peer has decided on it, and
/// the peer sends its SETUP only once it admitted the session. A session
/// that ends before the SETUP arrived was refused.
async fn judged(session: Session) -> (LinkId, bool) {
    let moq = session.moq();
    let implementation = moq.peer_implementation().await;
    let accepted =
        implementation.is_some() || n0_future::future::poll_once(moq.closed()).await.is_none();
    (session.inner.link, accepted)
}

/// Waits until `deadline`, or forever without one.
async fn sleep_until(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}
