//! Sessions from iroh clients, decided by a policy on their endpoint id.
//!
//! moq-tokio's server has no iroh backend, and an iroh session's auth request
//! would carry no peer identity anyway. So the media relay accepts iroh sessions
//! itself with [`IrohSessions`], and asks a [`Policy`] about each. On an open
//! relay, [`relay_policy`] lets each client publish only at its own paths, the
//! paths that name it: `live/<its id>/...` and `rooms/<its id>/...`.
//! Browsers come in through moq-relay's server, and [`browser_grant`] keeps
//! them to names under [`ANON`].

use std::{
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime},
};

use iroh::{
    EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, RouterBuilder},
};
use iroh_live_node::{
    BroadcastTicket, DECIDE_TIMEOUT, Grant, SessionRequest,
    layout::{self, LiveLayout},
    policy::{self, Authorization, DynPolicy, Event, PeerRequest, Policy},
};
use iroh_live_rooms::RoomsLayout;
use moq_net::{Prefix, Prefixes};
use moq_relay::cluster::Cluster;
use n0_error::e;
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    Access, Error,
    access::session_end,
    pull::{Client, PullGuard, Pulls},
};

/// How long a closing session gets to tell its peer when the media relay shuts down.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// How long a session the relay asked to reconnect keeps serving before the relay closes it.
///
/// The client dials its new session meanwhile, so its broadcasts move over
/// without a gap.
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);

/// The protocol handler that accepts iroh clients' MoQ sessions into the cluster.
///
/// It decides each session with the relay's [`Access::set_iroh_policy`], by
/// default [`Access::default_iroh_policy`]. A rejection closes
/// the session with the rejection's code. An authorization's grant bounds
/// what the client publishes into the cluster and what it reads from it,
/// and the session closes when the authorization expires.
#[derive(Clone, derive_more::Debug)]
pub(crate) struct IrohSessions {
    #[debug(skip)]
    cluster: Cluster,
    /// Pulls the broadcasts that sessions name by ticket.
    pulls: Pulls,
    access: Access,
    /// moq-relay's session limits and drain, which iroh sessions share with browsers.
    #[debug(skip)]
    served: Served,
    /// Cancelled when the router shuts down or the owning relay drops, which closes every session.
    shutdown: CancellationToken,
}

/// The parts of moq-relay that bound and drain its own sessions.
#[derive(Clone)]
pub(crate) struct Served {
    /// The per-session limits moq-relay gives a client, `[limits.client]`.
    limits: moq_net::session::Limits,
    /// moq-relay's drain: a session counted here gets a GOAWAY when it starts.
    drain: moq_relay::shutdown::Observer,
}

impl Served {
    /// Takes the limits and drain of `relay`.
    pub(crate) fn new(relay: &moq_relay::Relay) -> Self {
        Self {
            limits: client_limits(&relay.config().limits.client),
            drain: relay.shutdown().clone(),
        }
    }

    /// Reports whether moq-relay's drain has started.
    fn draining(&self) -> bool {
        let mut drain = self.drain.clone();
        n0_future::future::now_or_never(drain.started()).is_some()
    }
}

/// Returns the session limits of `[limits.client]`, as moq-relay applies them to its clients.
// TODO(upstream): moq-relay resolves these in `limits::Client::resolve`,
// which is crate-private. Call it once it is public.
fn client_limits(config: &moq_relay::limits::Client) -> moq_net::session::Limits {
    let mut limits = moq_net::session::Limits::default();
    limits.announces = config.announces;
    limits.live_edges = (config.live_edges > 0).then_some(config.live_edges);
    limits
}

impl IrohSessions {
    /// Creates the handler for `cluster`, which decides sessions with `access`.
    ///
    /// A session that names a ticket in its path pulls the ticket's
    /// broadcast, as a browser's does, if `pulls` let it. A session that may
    /// not pull, or would exceed the pulls' [`Limits`](crate::pull::Limits),
    /// is refused.
    ///
    /// Each session gets moq-relay's client limits, and drains with a GOAWAY
    /// when moq-relay drains, as [`Served`] holds them.
    pub(crate) fn new(cluster: Cluster, pulls: Pulls, access: Access, served: Served) -> Self {
        Self {
            cluster,
            pulls,
            access,
            served,
            shutdown: CancellationToken::new(),
        }
    }

    /// Returns a guard that stops this handler and its clones when dropped.
    ///
    /// The router holds clones of the handler, so the relay that owns it
    /// holds this guard: once it drops, every live session closes and new
    /// ones are refused, while the router keeps serving its other protocols.
    pub(crate) fn stop_on_drop(&self) -> DropGuard {
        self.shutdown.clone().drop_guard()
    }

    /// Mounts this handler on `router` under every ALPN in [`moq_transport_iroh::alpns`].
    pub(crate) fn mount(self, mut router: RouterBuilder) -> RouterBuilder {
        for alpn in moq_transport_iroh::alpns() {
            router = router.accept(alpn, self.clone());
        }
        router
    }

    /// Runs one session until it closes or the media relay shuts down.
    async fn serve(&self, connection: Connection) -> Result<(), AcceptError> {
        // A stopped relay admits nobody, and drops a session it was admitting,
        // with its pull.
        let admitted = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => {
                debug!("the relay stopped, refusing an iroh client");
                return Err(AcceptError::from_err(moq_net::Error::Cancel));
            }
            admitted = self.admit(connection) => admitted?,
        };
        let Admitted {
            session,
            driver,
            expires,
            bound,
            recheck,
            access_changes,
            pull,
            serving,
        } = admitted;
        // Held while the session runs.
        let _pull = pull.map(|(pull, name)| crate::hold_pull(pull, name));
        let drains = serving.is_some();
        self.run(
            session,
            driver,
            expires,
            bound,
            &recheck,
            access_changes,
            drains,
        )
        .await;
        // Counted in moq-relay's drain until the session ended.
        drop(serving);
        Ok(())
    }

    /// Decides an iroh client's session and completes its handshake.
    async fn admit(&self, connection: Connection) -> Result<Admitted, AcceptError> {
        let peer = connection.remote_id();
        let transport =
            moq_transport_iroh::Transport::new(connection).map_err(AcceptError::from_err)?;
        let handshake = tokio::time::timeout(
            moq_transport_iroh::HANDSHAKE_TIMEOUT,
            moq_net::Server::new().handshake(moq_net::time::Instant::now(), transport),
        )
        .await
        .map_err(|_| AcceptError::from_err(moq_net::Error::Timeout))?
        .map_err(AcceptError::from_err)?;
        // Logged without the query: a token rides it as `?jwt=`.
        let session = SessionRequest::from_handshake(&handshake);
        let path = session.path().to_owned();
        // A ticket the relay pulls for the session, read under the name it asked for.
        let requested = match requested_ticket(handshake.path()) {
            Ok(requested) => requested,
            Err(err) => {
                info!(error = %err, "refusing an iroh client");
                handshake.close(moq_net::Error::Unauthorized);
                return Err(AcceptError::from_err(err));
            }
        };
        let dialed = PeerRequest::new(peer, session.clone(), Event::Connect);
        // Marked seen before the decision, so a change during it is not
        // missed, and one before it does not decide the session again at once.
        let mut access_changes = self.access.changes();
        access_changes.mark_unchanged();
        let admitted = match &requested {
            None => self.decide(&dialed).await.map(|authorization| {
                let recheck = (authorization.grant.clone(), dialed.clone());
                (authorization, false, vec![recheck])
            }),
            Some((_, ticket)) => self.decide_ticket(peer, &dialed, ticket).await,
        };
        let (authorization, reads_ticket, decided) = match admitted {
            Ok(admitted) => admitted,
            Err(rejection) => {
                info!(
                    reason = rejection.reason(),
                    code = %rejection.code(),
                    "the policy rejected the iroh client",
                );
                handshake.close(rejection.code().clone());
                return Err(AcceptError::from_err(rejection));
            }
        };
        let bound = session
            .presents_credential()
            .then(|| self.access.session_bound())
            .flatten();
        let recheck = decided
            .into_iter()
            .map(|(grant, request)| Decided {
                request: PeerRequest::new(
                    *request.peer(),
                    request.request().clone(),
                    Event::Reauthorize,
                ),
                grant,
            })
            .collect();
        // The ticket's broadcast, mounted at the name the session asked for.
        // A session that cannot have it there is refused rather than served
        // the cluster at that name, where others may publish.
        let mounted = match &requested {
            Some((name, ticket)) => match crate::pull::mounted(&self.cluster, name, ticket) {
                Some(mounted) => Some(mounted),
                None => {
                    info!("refusing an iroh client whose ticket cannot be mounted");
                    handshake.close(moq_net::Error::InvalidPath);
                    return Err(AcceptError::from_err(moq_net::Error::InvalidPath));
                }
            },
            None => None,
        };
        let pull = match &requested {
            Some((name, ticket)) => {
                let at_ticket = PeerRequest::new(
                    peer,
                    session.clone().with_path(ticket.path().as_str()),
                    Event::Connect,
                );
                let pull = self
                    .access
                    .start_pull(
                        &self.pulls,
                        Client::Peer(peer),
                        name,
                        ticket,
                        reads_ticket,
                        Some(&at_ticket),
                    )
                    .await;
                match pull {
                    Ok(pull) => pull.map(|pull| (pull, name.clone())),
                    Err(err) => {
                        info!(error = %err, "refusing the iroh client's pull");
                        let code = match err {
                            crate::Error::PullDenied { .. } => moq_net::Error::Unauthorized,
                            _ => moq_net::Error::TooManyRequests,
                        };
                        handshake.close(code);
                        return Err(AcceptError::from_err(err));
                    }
                }
            }
            None => None,
        };
        let grant = &authorization.grant;
        // An empty half of the grant scopes to nothing, which moq refuses, so
        // the session then gets no origin for it.
        let publish = (!grant.publish.is_empty())
            .then(|| self.cluster.origin.scope("", &grant.publish))
            .transpose()
            .map_err(AcceptError::from_err)?;
        // A session that names a ticket reads the pulled broadcast at that
        // name, if the decision at the ticket's path lets it read there.
        let mut reads = grant.subscribe.clone();
        if let Some((name, _)) = &requested
            && reads_ticket
            && let Ok(alias) = name.parse::<Prefix>()
        {
            reads.extend([alias]);
        }
        let serving = (!reads.is_empty())
            .then(|| {
                mounted
                    .map_or_else(
                        || self.cluster.origin.consume(),
                        |cluster| cluster.origin.consume(),
                    )
                    .scope("", &reads)
            })
            .transpose()
            .map_err(AcceptError::from_err)?;
        let mut handshake = handshake.with_limits(self.served.limits);
        if let Some(serving) = serving {
            handshake = handshake.with_publisher(serving);
        }
        if let Some(publish) = publish {
            handshake = handshake.with_subscriber(publish);
        }
        // Counted before the reply, as moq-relay counts its sessions, so a
        // drain that starts meanwhile waits for this one. A session that
        // arrives once the drain started is not counted: an iroh-live client
        // dials it on the GOAWAY, and leaves its old session only once the
        // new one is up, so a drain that waited for it would never end
        // early. It serves until the drain's deadline, or until the relay
        // stops.
        let draining = (!self.served.draining()).then(|| self.served.drain.serve());
        // Bounded by the drain's deadline too, so a peer that stalls the
        // reply cannot hold the drain past it.
        let reply = self.served.drain.until_deadline(handshake.ok());
        let (session, driver) = tokio::time::timeout(moq_transport_iroh::HANDSHAKE_TIMEOUT, reply)
            .await
            .map_err(|_| AcceptError::from_err(moq_net::Error::Timeout))?
            .ok_or_else(|| AcceptError::from_err(moq_net::Error::GoawayTimeout))?
            .map_err(AcceptError::from_err)?;
        info!(%path, grant = ?authorization.grant, reads_ticket, expires = ?authorization.expires, ?bound, "iroh client admitted");
        Ok(Admitted {
            session,
            driver,
            expires: authorization.expires,
            bound,
            recheck,
            access_changes,
            pull,
            serving: draining,
        })
    }

    /// Asks the session policy about `request` within the decide timeout.
    async fn decide(&self, request: &PeerRequest) -> policy::Decision {
        moq_ext_access::policy::decide_within(&*self.access.iroh_policy(), request, DECIDE_TIMEOUT)
            .await
    }

    /// Decides a session that names `ticket`, which the relay pulls for it.
    ///
    /// The session's own rights are decided at the path it dialed, where a
    /// rejection only leaves it without them. Whether it reads the ticket is
    /// decided at the ticket's path, which must admit the session. Returns
    /// the authorization, whether it reads the ticket, and each decision that
    /// admitted it.
    async fn decide_ticket(
        &self,
        peer: EndpointId,
        dialed: &PeerRequest,
        ticket: &BroadcastTicket,
    ) -> Result<(Authorization, bool, Vec<(Grant, PeerRequest)>), policy::Rejection> {
        let at_ticket = PeerRequest::new(
            peer,
            dialed.request().clone().with_path(ticket.path().as_str()),
            Event::Connect,
        );
        let mount = self.decide(&at_ticket).await?;
        let reads_ticket = mount.grant.allows_subscribe(ticket.path().as_str());
        let mut decided = vec![(mount.grant.clone(), at_ticket)];
        let own = match self.decide(dialed).await {
            Ok(own) => {
                decided.push((own.grant.clone(), dialed.clone()));
                own
            }
            Err(rejection) => {
                debug!(
                    reason = rejection.reason(),
                    "the ticket's session gets no rights at the dialed path"
                );
                Authorization::default()
            }
        };
        let expires = [mount.expires, own.expires].into_iter().flatten().min();
        Ok((
            Authorization {
                grant: own.grant,
                expires,
            },
            reads_ticket,
            decided,
        ))
    }

    /// Runs an admitted session until it ends, its authorization `expires`, or the media relay shuts down.
    ///
    /// When the access changes, the decisions in `recheck` are made again,
    /// and their earliest expiry replaces `expires`. A session that reaches
    /// its `--max-session` `bound` first, or whose grant changed, is asked to
    /// reconnect, and moq-relay's drain asks it the same. A session asked to
    /// leave is still decided: it closes when its authorization expires or
    /// is refused, if that comes before the client leaves. A session that
    /// arrived after the drain started `drains` not, and gets no GOAWAY.
    #[allow(
        clippy::too_many_arguments,
        reason = "the parts of one admitted session"
    )]
    async fn run(
        &self,
        session: moq_net::Session,
        driver: moq_net::Driver,
        mut expires: Option<SystemTime>,
        mut bound: Option<SystemTime>,
        recheck: &[Decided],
        access_changes: watch::Receiver<u64>,
        drains: bool,
    ) {
        let run = moq_net::time::run(driver);
        tokio::pin!(run);
        let mut access_changes = (!recheck.is_empty()).then_some(access_changes);
        // The decision made again on an access change. It runs beside the
        // driver, so a slow policy never stalls the session, and a newer
        // change replaces it.
        let mut deciding: Option<Pin<Box<dyn Future<Output = Redecided> + Send + '_>>> = None;
        let mut drain = self.served.drain.clone();
        // moq-relay's drain of the session: its GOAWAY, then the wait for the client to leave.
        let mut draining: Option<Pin<Box<dyn Future<Output = ()> + Send + '_>>> = None;
        // When the relay closes a session it asked to reconnect, if the client did not leave.
        let mut leave_by: Option<SystemTime> = None;
        let code = loop {
            let (deadline, bounded) = session_end(expires, bound);
            let changed = async {
                match access_changes.as_mut() {
                    Some(changes) => changes.changed().await.is_ok(),
                    None => std::future::pending().await,
                }
            };
            // Whether the session was asked to leave, by the relay or by its drain.
            let asked = draining.is_some() || leave_by.is_some();
            tokio::select! {
                err = &mut run => {
                    debug!(error = %err, "iroh session ended");
                    return;
                }
                () = self.shutdown.cancelled() => break moq_net::Error::Cancel,
                () = drain.started(), if drains && !asked => {
                    info!("the relay is draining, asking the iroh client to reconnect");
                    draining = Some(Box::pin(self.served.drain.drain_session(&session)));
                }
                // The drain closed the session at its deadline, or saw the client leave.
                () = poll_some(&mut draining) => break moq_net::Error::GoawayTimeout,
                // A session the relay asked to reconnect before the drain gets no
                // second GOAWAY, and still ends with the drain.
                _ = self.served.drain.until_deadline(std::future::pending::<()>()) => {
                    break moq_net::Error::GoawayTimeout;
                }
                () = until(deadline) => {
                    if !bounded {
                        info!("the iroh client's authorization expired, closing its session");
                        break moq_net::Error::Expired;
                    }
                    info!("the iroh client's session reached --max-session, asking it to reconnect");
                    // From here on the token's own expiry ends the session.
                    bound = None;
                    match reconnect(&session, asked, leave_by) {
                        Ok(by) => leave_by = Some(by),
                        Err(code) => break code,
                    }
                }
                () = until(leave_by) => {
                    debug!("the iroh client did not reconnect in time, closing its session");
                    break moq_net::Error::Cancel;
                }
                live = changed => {
                    if !live {
                        access_changes = None;
                        continue;
                    }
                    deciding = Some(Box::pin(self.decide_again(recheck, expires)));
                }
                decided = poll_some(&mut deciding) => {
                    deciding = None;
                    match decided {
                        Err(Ending::Close(code)) => break code,
                        Err(Ending::Reconnect) => match reconnect(&session, asked, leave_by) {
                            Ok(by) => leave_by = Some(by),
                            Err(code) => break code,
                        },
                        Ok(now) if now != expires => {
                            info!(expires = ?now, "the access changed the session's expiry");
                            expires = now;
                        }
                        Ok(_) => {}
                    }
                }
            }
        };
        // The driver keeps running, so the session can tell its peer.
        session.abort(code);
        if tokio::time::timeout(CLOSE_GRACE, run).await.is_err() {
            warn!(grace = ?CLOSE_GRACE, "iroh session did not close in time");
        }
    }
}

/// Asks the client of `session` to reconnect, and returns when the relay closes the session if it did not.
///
/// A session already `asked` to leave, by an earlier GOAWAY or by the
/// drain, gets no second GOAWAY, and keeps `leave_by` if that is earlier.
/// Either way the session serves for at most [`DRAIN_DEADLINE`] more.
///
/// # Errors
///
/// Returns the code to close the session with if the GOAWAY cannot be sent.
fn reconnect(
    session: &moq_net::Session,
    asked: bool,
    leave_by: Option<SystemTime>,
) -> Result<SystemTime, moq_net::Error> {
    let by = SystemTime::now() + DRAIN_DEADLINE;
    if asked {
        return Ok(leave_by.map_or(by, |leave_by| leave_by.min(by)));
    }
    let goaway = moq_net::goaway::Goaway::new().with_timeout(Some(DRAIN_DEADLINE));
    match session.goaway(goaway) {
        Ok(()) => Ok(by),
        Err(err) => {
            debug!(error = %err, "could not send the GOAWAY");
            Err(moq_net::Error::Cancel)
        }
    }
}

/// Awaits the future in `slot`, or forever while it is empty.
async fn poll_some<T>(slot: &mut Option<Pin<Box<dyn Future<Output = T> + Send + '_>>>) -> T {
    match slot.as_mut() {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}

impl IrohSessions {
    /// Makes the decisions in `recheck` again, and returns their earliest expiry.
    ///
    /// A policy that does not decide in time leaves the session as it is,
    /// until `current`, and the next access change asks it again.
    ///
    /// # Errors
    ///
    /// Returns how to end the session if a decision now rejects it or changed its grant.
    async fn decide_again(&self, recheck: &[Decided], current: Option<SystemTime>) -> Redecided {
        let mut expires = None;
        for decided in recheck {
            let decision = self.decide(&decided.request).await;
            if let Err(rejection) = &decision
                && matches!(rejection.code(), moq_net::Error::Timeout)
            {
                warn!(
                    timeout = ?DECIDE_TIMEOUT,
                    "the policy did not decide the session again in time, keeping it as it is",
                );
                return Ok(current);
            }
            match (&decision, reauthorized(&decision, &decided.grant)) {
                (_, Ok(now)) => expires = [expires, now].into_iter().flatten().min(),
                (Err(rejection), Err(ending)) => {
                    info!(
                        reason = rejection.reason(),
                        code = %rejection.code(),
                        "the access changed and the policy now rejects the session, closing it",
                    );
                    return Err(ending);
                }
                (Ok(authorization), Err(ending)) => {
                    info!(
                        grant = ?authorization.grant,
                        "the access changed the session's grant, asking the client to reconnect",
                    );
                    return Err(ending);
                }
            }
        }
        debug!("the access changed, and the session's grant did not");
        Ok(expires)
    }
}

/// A live session's decisions made again: until when it serves, or how it ends.
type Redecided = Result<Option<SystemTime>, Ending>;

/// How the relay ends a session that it no longer serves as it admitted it.
#[derive(Debug)]
enum Ending {
    /// Closes the session with this code, which a client takes as a refusal of its token.
    Close(moq_net::Error),
    /// Sends a GOAWAY, so the client dials a new session with the same token.
    Reconnect,
}

/// Returns until when a session admitted with `admitted` keeps serving, given the decision made again now.
///
/// The session keeps serving until the decision's expiry, `None` for never,
/// if the grant did not change.
///
/// # Errors
///
/// Returns how to end the session otherwise. A rejection closes it. A token
/// that still verifies is never a refusal: a changed grant, wider or
/// narrower, asks the client to reconnect. A narrower grant thus serves for
/// at most [`DRAIN_DEADLINE`] more.
fn reauthorized(
    decision: &policy::Decision,
    admitted: &Grant,
) -> Result<Option<SystemTime>, Ending> {
    match decision {
        Err(rejection) => Err(Ending::Close(rejection.code().clone())),
        Ok(authorization) if authorization.grant != *admitted => Err(Ending::Reconnect),
        Ok(authorization) => Ok(authorization.expires),
    }
}

/// A decision about a live session, as the relay makes it again when the access changes.
struct Decided {
    request: PeerRequest,
    /// The grant the decision gave when the session was admitted.
    grant: Grant,
}

/// An iroh client's session after its handshake, before it runs.
struct Admitted {
    session: moq_net::Session,
    driver: moq_net::Driver,
    /// When the decisions that admitted the session expire, `None` for never.
    expires: Option<SystemTime>,
    /// When the session reaches the relay's `--max-session`, if it presented a credential.
    bound: Option<SystemTime>,
    /// The decisions to make again when the access changes.
    recheck: Vec<Decided>,
    /// Sees the access changes since the session was decided.
    access_changes: watch::Receiver<u64>,
    /// The pull of the ticket the session named, with that name.
    pull: Option<(PullGuard, String)>,
    /// Counts the session in moq-relay's drain while it runs, unless it arrived after the drain started.
    serving: Option<moq_relay::shutdown::Serving>,
}

/// Waits until `deadline`, or forever without one.
async fn until(deadline: Option<SystemTime>) {
    match deadline {
        Some(deadline) => {
            let left = deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default();
            tokio::time::sleep(left).await;
        }
        None => std::future::pending().await,
    }
}

impl ProtocolHandler for IrohSessions {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let span = info_span!("iroh_client", peer = %connection.remote_id().fmt_short());
        self.serve(connection).instrument(span).await
    }

    async fn shutdown(&self) {
        self.shutdown.cancel();
    }
}

/// The prefix a browser without a token publishes under, as moq-relay's
/// anonymous rules name it.
pub(crate) const ANON: &str = "anon";

/// Returns the grant for a browser that dialed `path`: subscribe anywhere, publish under [`ANON`].
///
/// The rule is rooted at `/` and reduced to the dialed path, as moq-relay does
/// with its public rules. The grant itself is rooted at the dialed path, so
/// granting the unreduced rule would let a browser that dials `/live/<id>`
/// publish beneath it. [`ANON`] keeps a browser out of `live/` and `rooms/`,
/// whose paths name an iroh publisher.
///
/// # Errors
///
/// Returns an error if `path` is not a valid path.
pub(crate) fn browser_grant(path: &str) -> Result<moq_auth::Grant, moq_auth::Error> {
    let rules = browser_rules();
    let rule = moq_auth::Claims::default()
        .with_publish(rules.publish)
        .with_subscribe(rules.subscribe);
    let permissions = rule.authorize(path)?;
    Ok(moq_auth::Grant::new(
        permissions.publish,
        permissions.subscribe,
    ))
}

/// Returns what a browser may do without a token, rooted at `/`.
///
/// It may subscribe anywhere and publish under [`ANON`].
pub(crate) fn browser_rules() -> moq_auth::Permissions {
    moq_auth::Permissions::new(
        ANON.parse::<Prefix>().expect("a valid prefix"),
        Prefixes::all(),
    )
}

/// Returns the broadcast name a session asked for in its path, if any.
///
/// A URL carries the name percent-encoded, so `/my%20cam` asks for `my cam`.
/// A name that does not decode to UTF-8 is none.
pub(crate) fn requested_name(path: &str) -> Option<String> {
    let name = percent_encoding::percent_decode_str(raw_name(path))
        .decode_utf8()
        .ok()?;
    (!name.is_empty()).then(|| name.into_owned())
}

/// Returns the name in `path` as it was sent: without the leading slash and the query.
fn raw_name(path: &str) -> &str {
    path.split('?')
        .next()
        .unwrap_or_default()
        .trim_start_matches('/')
}

/// Returns the ticket a session asked for in its `path`, with the name it asked for it under.
///
/// A ticket is read from the raw path first: its own escapes are part of it,
/// and decoding them first would change what it names. Each spelling is
/// parsed once.
///
/// # Errors
///
/// Fails with [`Error::TokenInPath`] for a ticket that holds a token, since
/// a path shows up in logs, and with [`Error::NotOwner`] for a ticket whose
/// peer does not own its path. The relay serves a ticket's path whether it
/// pulls or the publisher pushed there, and a viewer takes what it reads as
/// the ticket peer's, so a ticket that names someone else's path would let
/// one peer's broadcast pass for another's.
pub(crate) fn requested_ticket(path: &str) -> Result<Option<(String, BroadcastTicket)>, Error> {
    let raw = raw_name(path);
    let (name, ticket) = match raw.parse::<BroadcastTicket>() {
        Ok(ticket) => (raw.to_owned(), ticket),
        Err(_) => {
            let Some(name) = requested_name(path) else {
                return Ok(None);
            };
            let Ok(ticket) = name.parse::<BroadcastTicket>() else {
                return Ok(None);
            };
            (name, ticket)
        }
    };
    if ticket.token().is_some() {
        return Err(e!(Error::TokenInPath));
    }
    if !crate::pull::owns(&ticket) {
        return Err(e!(Error::NotOwner {
            path: ticket.path().clone(),
            peer: ticket.peer(),
        }));
    }
    Ok(Some((name, ticket)))
}

/// Returns the policy of an open relay for iroh clients.
///
/// It admits every client to read the whole cluster and to publish at its
/// own paths: its own `live/` broadcasts and its room broadcasts, at the
/// paths that name its endpoint id.
#[must_use]
pub fn relay_policy() -> impl Policy<EndpointId> + Clone {
    layout::policy((LiveLayout::default(), RoomsLayout))
}

/// Returns the own paths of `peer`: `live/<peer>/...` and `rooms/<peer>/...`.
pub(crate) fn own_paths(peer: EndpointId) -> Prefixes {
    layout::grant(&(LiveLayout::default(), RoomsLayout), peer).publish
}

/// Returns the policy for iroh clients without a token on a private relay.
///
/// A client gets `anonymous`, the public prefixes rooted at `/`, and with
/// `own_paths` also publishes at its own paths. With neither, every client
/// is refused.
pub(crate) fn anonymous_policy(
    anonymous: &moq_auth::Permissions,
    own_paths: bool,
) -> Arc<dyn DynPolicy<EndpointId>> {
    if anonymous.is_empty() && !own_paths {
        return Arc::new(policy::from_fn(|_: &PeerRequest| {
            Err(policy::Rejection::new(
                "this relay admits only token holders, and the session presented no token",
            ))
        }));
    }
    let grant = Grant {
        subscribe: anonymous.subscribe.clone(),
        publish: anonymous.publish.clone(),
    };
    Arc::new(policy::from_fn(move |request: &PeerRequest| {
        let mut grant = grant.clone();
        if own_paths {
            grant
                .publish
                .extend(self::own_paths(*request.peer()).iter().cloned());
        }
        Ok(grant.into())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decide(policy: &dyn DynPolicy<EndpointId>, peer: EndpointId) -> Option<Grant> {
        let request = PeerRequest::new(peer, SessionRequest::default(), Event::Connect);
        n0_future::future::block_on(DynPolicy::decide(policy, &request))
            .ok()
            .map(|authorization| authorization.grant)
    }

    #[test]
    fn the_anonymous_policy_follows_the_prefixes_and_own_paths() {
        let id = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let own = format!("live/{id}/cam");
        let none = moq_auth::Permissions::default();
        assert!(decide(&*anonymous_policy(&none, false), id).is_none());
        let grant = decide(&*anonymous_policy(&none, true), id).expect("admitted");
        assert!(grant.allows_publish(&own));
        assert!(grant.allows_publish(&format!("rooms/{id}/topic/cam")));
        assert!(!grant.allows_subscribe(&own));
        let demo = moq_auth::Permissions::new(
            "demo".parse::<Prefix>().unwrap(),
            "demo".parse::<Prefix>().unwrap(),
        );
        let grant = decide(&*anonymous_policy(&demo, false), id).expect("admitted");
        assert!(grant.allows_publish("demo/cam") && grant.allows_subscribe("demo/cam"));
        assert!(!grant.allows_publish(&own) && !grant.allows_subscribe(&own));
        let grant = decide(&*anonymous_policy(&demo, true), id).expect("admitted");
        assert!(grant.allows_publish(&own) && grant.allows_publish("demo/cam"));
        let other = iroh::SecretKey::from_bytes(&[6; 32]).public();
        assert!(!grant.allows_publish(&format!("live/{other}/cam")));
    }

    /// A key change that changes a token's grant reconnects its session, one that rejects the token closes it.
    #[test]
    fn a_changed_grant_reconnects_and_a_rejection_closes() {
        let admitted = Grant::publish_under("tokens".parse::<Prefix>().unwrap());
        let wider = admitted.union(&Grant::publish_under("other".parse::<Prefix>().unwrap()));
        let decided = |grant: &Grant| -> policy::Decision { Ok(grant.clone().into()) };
        for now in [&wider, &Grant::everything(), &Grant::subscribe_only()] {
            assert!(matches!(
                reauthorized(&decided(now), &admitted),
                Err(Ending::Reconnect)
            ));
        }
        // A narrower grant is not a refusal, since the token still verifies.
        assert!(matches!(
            reauthorized(&decided(&admitted), &wider),
            Err(Ending::Reconnect)
        ));
        assert!(matches!(
            reauthorized(&decided(&admitted), &admitted),
            Ok(None)
        ));
        let expired = policy::Rejection::new("expired").with_code(moq_net::Error::Expired);
        assert!(matches!(
            reauthorized(&Err(expired), &admitted),
            Err(Ending::Close(moq_net::Error::Expired))
        ));
        assert!(matches!(
            reauthorized(&Err(policy::Rejection::new("gone")), &admitted),
            Err(Ending::Close(moq_net::Error::Unauthorized))
        ));
    }

    /// The same grant with a new expiry keeps the session, which then serves until that expiry.
    #[test]
    fn a_new_expiry_alone_keeps_the_session_until_then() {
        let grant = Grant::subscribe_only();
        let soon = SystemTime::now() + Duration::from_secs(60);
        let decision = Ok(Authorization {
            grant: grant.clone(),
            expires: Some(soon),
        });
        assert_eq!(reauthorized(&decision, &grant).ok(), Some(Some(soon)));
        // The bound still ends the session first when it is earlier.
        let bound = SystemTime::now() + Duration::from_secs(30);
        assert_eq!(session_end(Some(soon), Some(bound)), (Some(bound), true));
        assert_eq!(session_end(Some(soon), None), (Some(soon), false));
        assert_eq!(session_end(None, Some(bound)), (Some(bound), true));
    }

    #[test]
    fn a_client_publishes_only_under_its_own_id() {
        let id = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let other = iroh::SecretKey::from_bytes(&[6; 32]).public();
        let request = PeerRequest::new(id, SessionRequest::default(), Event::Connect);
        let scope = n0_future::future::block_on(Policy::decide(&relay_policy(), &request))
            .expect("admitted")
            .grant
            .publish;
        assert!(scope.matches(&format!("live/{id}/cam")));
        assert!(scope.matches(&format!("rooms/{id}/topic/cam")));
        assert!(!scope.matches(&format!("live/{other}/cam")));
        assert!(!scope.matches(&format!("rooms/{other}/topic/cam")));
        assert!(!scope.matches("cam"));
    }

    /// Returns whether [`browser_grant`] lets a browser at the root publish at `path`.
    fn a_browser_may_publish(path: &str) -> bool {
        browser_grant("/")
            .expect("a grant")
            .publish
            .path
            .matches(path)
    }

    #[test]
    fn a_browser_publishes_under_anon() {
        assert!(a_browser_may_publish("anon/hello"));
        assert!(a_browser_may_publish("anon/hello/cam"));
        assert!(!a_browser_may_publish("hello"));
        assert!(
            !a_browser_may_publish("anonx/cam"),
            "a prefix ends at a segment"
        );
        assert!(!a_browser_may_publish("live/someone/cam"));
        assert!(!a_browser_may_publish("rooms/someone/topic/cam"));
    }

    /// The grant is rooted at the dialed path, so its publish half must not reach below it.
    #[test]
    fn a_browser_grant_is_reduced_to_the_dialed_path() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        for dialed in [
            format!("/live/{peer}"),
            format!("/rooms/{peer}/topic"),
            "/live".to_owned(),
            "/hello".to_owned(),
        ] {
            let grant = browser_grant(&dialed).expect("a grant");
            assert!(
                !grant.publish.path.matches("cam"),
                "a browser at {dialed} may publish cam beneath it"
            );
            assert!(grant.subscribe.path.matches("cam"), "{dialed}");
        }
        // A path under the anonymous prefix may be published at and beneath.
        let grant = browser_grant("/anon/hello").expect("a grant");
        assert!(grant.publish.path.matches(""));
        assert!(grant.publish.path.matches("cam"));
        let grant = browser_grant("/anon").expect("a grant");
        assert!(grant.publish.path.matches("cam"));
    }

    /// A browser that dials a ticket reads it, and publishes nothing beneath it.
    #[test]
    fn a_browser_at_a_ticket_path_publishes_nothing() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let path = LiveLayout::default().path(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, path);
        let grant = browser_grant(&format!("/{ticket}")).expect("a grant");
        assert!(grant.publish.path.is_empty());
        assert!(grant.subscribe.path.matches(""));
    }

    /// A browser cannot publish at the name a pull is read under.
    ///
    /// Pulls are read at the ticket's spelling, which is outside `anon/`.
    #[test]
    fn a_browser_cannot_publish_at_a_pulled_name() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let path = LiveLayout::default().path(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, path);
        let full = ticket.to_string();
        let bare = full.strip_prefix("irl:").expect("a ticket prefix");
        assert!(!a_browser_may_publish(&full));
        assert!(!a_browser_may_publish(&full.to_ascii_uppercase()));
        assert!(!a_browser_may_publish(bare));
    }

    /// A ticket whose peer does not own its path is refused, whatever it is pushed or pulled.
    #[test]
    fn a_requested_ticket_must_name_its_paths_owner() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let mallory = iroh::SecretKey::from_bytes(&[8; 32]).public();
        let own = LiveLayout::default().path(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, own.clone());
        let (_, found) = requested_ticket(&format!("/{ticket}"))
            .expect("an owned ticket")
            .expect("a ticket");
        assert_eq!(found.peer(), peer);

        let forged = BroadcastTicket::at(mallory, own);
        let err = requested_ticket(&format!("/{forged}")).expect_err("a forged owner");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
        let custom =
            BroadcastTicket::at(peer, moq_net::Path::new("fleet/kiosk/cam").expect("a path"));
        let err = requested_ticket(&format!("/{custom}")).expect_err("no verifiable owner");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
    }

    #[test]
    fn a_requested_name_drops_the_slash_and_the_query() {
        assert_eq!(requested_name("/abc?jwt=x").as_deref(), Some("abc"));
        assert_eq!(requested_name(""), None);
        assert_eq!(requested_name("/"), None);
    }

    #[test]
    fn a_requested_name_is_percent_decoded() {
        assert_eq!(requested_name("/my%20cam").as_deref(), Some("my cam"));
        assert_eq!(
            requested_name("/caf%C3%A9?jwt=x").as_deref(),
            Some("caf\u{e9}")
        );
        assert_eq!(requested_name("/100%25").as_deref(), Some("100%"));
        assert_eq!(requested_name("/%FF"), None);
    }
}
