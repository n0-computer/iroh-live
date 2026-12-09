//! Sessions from identified clients: iroh nodes, decided by a policy on their endpoint id.
//!
//! moq-relay has no iroh listener, so [`IrohSessions`] accepts iroh sessions
//! and asks a [`Policy`](iroh_live_node::policy::Policy) about each, with the
//! shared rules from [`admission`](crate::admission).

use std::{
    pin::Pin,
    time::{Duration, SystemTime},
};

use iroh::{
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, RouterBuilder},
};
use iroh_live_node::{
    BroadcastTicket, DECIDE_TIMEOUT, Grant, SessionRequest,
    policy::{self, Authorization, Event, PeerRequest},
};
use moq_net::{Prefix, SessionError};
use moq_relay::cluster::Cluster;
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    Access,
    admission::{HeldPull, requested_ticket},
    cluster, paths,
    pull::{Client, Pulls},
};

/// How long a closing session gets to tell its peer when the media relay shuts down.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// How long a session asked to reconnect keeps serving, so the client moves over without a gap.
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);

/// The protocol handler that accepts iroh clients' MoQ sessions into the cluster.
///
/// Each session is decided by the iroh policy (see [`Access::set_iroh_policy`]),
/// whose grant bounds what the client publishes and reads. A rejection closes
/// the session with its code; at expiry the session gets a GOAWAY, so the
/// client reconnects with a renewed token or is refused.
#[derive(Clone, derive_more::Debug)]
pub(crate) struct IrohSessions {
    #[debug(skip)]
    cluster: Cluster,
    /// Pulls the broadcasts that sessions name by ticket.
    pulls: Pulls,
    access: Access,
    /// The relays that may link to this one as cluster peers.
    peers: cluster::Peers,
    /// Cancelled when the router shuts down or the relay drops, closing every session.
    shutdown: CancellationToken,
}

impl IrohSessions {
    /// Creates the handler for `cluster`, which decides sessions with `access`.
    ///
    /// A session that names a ticket pulls it if `access` lets it, and is
    /// refused if it may not read the ticket's path or would exceed the
    /// [`Limits`](crate::pull::Limits). A session that requests
    /// [`cluster::LINK_PATH`] is a cluster link, which only `peers` may open.
    pub(crate) fn new(
        cluster: Cluster,
        pulls: Pulls,
        access: Access,
        peers: cluster::Peers,
    ) -> Self {
        Self {
            cluster,
            pulls,
            access,
            peers,
            shutdown: CancellationToken::new(),
        }
    }

    /// Returns a guard that stops this handler and its clones when dropped.
    ///
    /// Live sessions close and new ones are refused; the router keeps serving
    /// its other protocols.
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
        // A stopped relay drops a session it was admitting, with its pull.
        let admitted = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => {
                debug!("the relay stopped, refusing an iroh client");
                return Err(AcceptError::from_err(moq_net::Error::from(SessionError::Cancel)));
            }
            admitted = self.admit(connection) => admitted?,
        };
        let Admitted {
            session,
            driver,
            end,
            recheck,
            access_changes,
            pull: _pull,
        } = admitted;
        self.run(session, driver, end, &recheck, access_changes)
            .await;
        Ok(())
    }

    /// Decides an iroh client's session and completes its handshake.
    async fn admit(&self, connection: Connection) -> Result<Admitted, AcceptError> {
        let peer = connection.remote_id();
        let transport =
            moq_transport_iroh::Transport::new(connection).map_err(AcceptError::from_err)?;
        let handshake = tokio::time::timeout(
            moq_transport_iroh::HANDSHAKE_TIMEOUT,
            moq_net::Server::new().handshake(moq_net::clock::Instant::now(), transport),
        )
        .await
        .map_err(|_| AcceptError::from_err(moq_net::Error::Timeout))?
        .map_err(AcceptError::from_err)?;
        if cluster::is_link_path(handshake.path()) {
            return self.admit_link(peer, handshake).await;
        }
        // Logged without the query: a token rides it as `?jwt=`.
        let session = SessionRequest::from_handshake(&handshake);
        let path = session.path().to_owned();
        // A named ticket, with the request at its path that decides whether
        // the session reads and pulls it.
        let requested = match requested_ticket(handshake.path()) {
            Ok(requested) => requested.map(|(name, ticket)| {
                let at_ticket = PeerRequest::new(
                    peer,
                    session.clone().with_path(ticket.path().as_str()),
                    Event::Connect,
                );
                (name, ticket, at_ticket)
            }),
            Err(err) => {
                info!(error = %err, "refusing an iroh client");
                handshake.close(SessionError::Unauthorized.into());
                return Err(AcceptError::from_err(err));
            }
        };
        let dialed = PeerRequest::new(peer, session.clone(), Event::Connect);
        // Marked seen before deciding, so a change during the decision is not
        // missed.
        let mut access_changes = self.access.changes();
        access_changes.mark_unchanged();
        let admitted = match &requested {
            None => self.decide(&dialed).await.map(|authorization| {
                let recheck = vec![Decided::new(authorization.grant.clone(), &dialed)];
                (authorization, false, recheck)
            }),
            Some((_, ticket, at_ticket)) => self.decide_ticket(&dialed, ticket, at_ticket).await,
        };
        // Refuse an already-expired decision, or the session would loop on
        // reconnects.
        let admitted = admitted.and_then(|(authorization, reads_ticket, decided)| {
            if authorization
                .expires
                .is_some_and(|expires| expires <= SystemTime::now())
            {
                return Err(policy::Rejection::new("the authorization expired")
                    .with_code(SessionError::Expired));
            }
            Ok((authorization, reads_ticket, decided))
        });
        let (authorization, reads_ticket, recheck) = match admitted {
            Ok(admitted) => admitted,
            Err(rejection) => {
                info!(
                    reason = rejection.reason(),
                    code = %rejection.code(),
                    "the policy rejected the iroh client",
                );
                handshake.close(rejection.code().clone().into());
                return Err(AcceptError::from_err(rejection));
            }
        };
        // A session that presents a credential ends at `--max-session` from now.
        let start = session.presents_credential().then(SystemTime::now);
        // A session that cannot get the ticket's broadcast at its name is
        // refused rather than served whatever others publish there.
        let mounted = match &requested {
            Some((name, ticket, _)) => match crate::pull::mounted(&self.cluster, name, ticket) {
                Some(mounted) => Some(mounted),
                None => {
                    info!("refusing an iroh client whose ticket cannot be mounted");
                    let refused = moq_net::Error::from(SessionError::ProtocolViolation);
                    handshake.close(refused.clone());
                    return Err(AcceptError::from_err(refused));
                }
            },
            None => None,
        };
        let pull = match &requested {
            Some((name, ticket, at_ticket)) => {
                let pull = self
                    .access
                    .pull_ticket(
                        &self.pulls,
                        Client::Peer(peer),
                        name.clone(),
                        ticket,
                        reads_ticket,
                        Some(at_ticket),
                    )
                    .await;
                match pull {
                    Ok(pull) => pull,
                    Err(err) => {
                        info!(error = %err, "refusing the iroh client's pull");
                        let code = match err {
                            crate::Error::PullDenied { .. } => SessionError::Unauthorized.into(),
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
        // Under the owned roots the client publishes only at its own paths.
        let own_publish = paths::own_publish(&grant.publish, "", Some(peer));
        // moq refuses an empty scope, so an empty half gets no origin.
        let publish = (!own_publish.is_empty())
            .then(|| self.cluster.origin.scope("", &own_publish))
            .transpose()
            .map_err(AcceptError::from_err)?;
        // The pulled broadcast, if the decision at the ticket's path allows it.
        let mut reads = grant.subscribe.clone();
        if let Some((name, _, _)) = &requested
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
        // No `requests()` here: on moq-lite-07 the session answers a token a
        // client presents in band with AUTH_ERROR (unsupported), and grants its
        // connection credential only what these scoped handles allow. A client
        // with renewed tokens keeps the session and presents them on the redial
        // that the expiry's GOAWAY asks for.
        let mut handshake = handshake;
        if let Some(serving) = serving {
            handshake = handshake.with_publisher(serving);
        }
        if let Some(publish) = publish {
            handshake = handshake.with_subscriber(publish);
        }
        let (session, driver) =
            tokio::time::timeout(moq_transport_iroh::HANDSHAKE_TIMEOUT, handshake.ok())
                .await
                .map_err(|_| AcceptError::from_err(moq_net::Error::Timeout))?
                .map_err(AcceptError::from_err)?;
        // The session also ends with the decision that allowed its pull.
        let pull_expires = pull.as_ref().and_then(|pull| pull.expires);
        let expires = earliest(authorization.expires, pull_expires);
        info!(%path, grant = ?authorization.grant, publish = ?own_publish, reads_ticket, ?expires, bounded = start.is_some(), "iroh client admitted");
        Ok(Admitted {
            session,
            driver,
            end: SessionEnd {
                expires,
                start,
                pull_expires,
            },
            recheck,
            access_changes,
            pull,
        })
    }

    /// Admits a cluster link from `peer`, if the relay lists it as a cluster peer.
    ///
    /// The access settings play no part: a listed peer links whatever
    /// tokens it holds, and any other endpoint is refused whatever its tokens
    /// grant. The link serves until it closes or the relay shuts down.
    async fn admit_link(
        &self,
        peer: iroh::EndpointId,
        handshake: moq_net::server::Handshake,
    ) -> Result<Admitted, AcceptError> {
        if !self.peers.admits(&peer) {
            info!("refusing a cluster link from an endpoint that --cluster-peer does not list");
            handshake.close(SessionError::Unauthorized.into());
            return Err(AcceptError::from_err(moq_net::Error::from(
                SessionError::Unauthorized,
            )));
        }
        let link = self.peers.link(&self.cluster);
        let handshake = handshake
            .with_publisher(link.publisher)
            .with_subscriber(link.subscriber)
            .with_limits(link.limits);
        let (session, driver) =
            tokio::time::timeout(moq_transport_iroh::HANDSHAKE_TIMEOUT, handshake.ok())
                .await
                .map_err(|_| AcceptError::from_err(moq_net::Error::Timeout))?
                .map_err(AcceptError::from_err)?;
        info!("cluster peer linked");
        Ok(Admitted {
            session,
            driver,
            end: SessionEnd {
                expires: None,
                start: None,
                pull_expires: None,
            },
            recheck: Vec::new(),
            access_changes: self.access.changes(),
            pull: None,
        })
    }

    /// Asks the session policy about `request` within the decide timeout.
    async fn decide(&self, request: &PeerRequest) -> policy::Decision {
        moq_ext_access::policy::decide_within(&*self.access.iroh_policy(), request, DECIDE_TIMEOUT)
            .await
    }

    /// Decides a session that names `ticket`, which the relay pulls for it.
    ///
    /// The dialed path's decision may reject without refusing the session;
    /// `at_ticket` must admit it. Returns the authorization, whether the
    /// session reads the ticket, and the decisions that admitted it.
    async fn decide_ticket(
        &self,
        dialed: &PeerRequest,
        ticket: &BroadcastTicket,
        at_ticket: &PeerRequest,
    ) -> Result<(Authorization, bool, Vec<Decided>), policy::Rejection> {
        let mount = self.decide(at_ticket).await?;
        let reads_ticket = mount.grant.allows_subscribe(ticket.path().as_str());
        let mut decided = vec![Decided::new(mount.grant.clone(), at_ticket)];
        let own = match self.decide(dialed).await {
            Ok(own) => {
                decided.push(Decided::new(own.grant.clone(), dialed));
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
        Ok((
            Authorization {
                grant: own.grant,
                expires: earliest(mount.expires, own.expires),
            },
            reads_ticket,
            decided,
        ))
    }

    /// Runs an admitted session until it ends, reaches its `end`, or the media relay shuts down.
    ///
    /// On an access change the decisions in `recheck` are made again and their
    /// earliest expiry, capped by the pull's, becomes the new end. At its end
    /// the session is asked to reconnect.
    async fn run(
        &self,
        session: moq_net::Session,
        driver: moq_net::Driver,
        end: SessionEnd,
        recheck: &[Decided],
        access_changes: watch::Receiver<u64>,
    ) {
        let SessionEnd {
            mut expires,
            start,
            pull_expires,
        } = end;
        let run = moq_net::clock::run(driver);
        tokio::pin!(run);
        let mut access_changes = (!recheck.is_empty()).then_some(access_changes);
        // Runs beside the driver so a slow policy never stalls the session; a
        // newer change replaces it.
        let mut deciding: Option<Pin<Box<dyn Future<Output = Redecided> + Send + '_>>> = None;
        let ending = loop {
            let (deadline, bounded) = match start {
                Some(start) => self.access.session_end(expires, start),
                None => (expires, false),
            };
            let changed = async {
                match access_changes.as_mut() {
                    Some(changes) => changes.changed().await.is_ok(),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                err = &mut run => {
                    debug!(error = %err, "iroh session ended");
                    return;
                }
                () = self.shutdown.cancelled() => break Ending::Close(SessionError::Cancel),
                () = until(deadline) => {
                    // A client with a renewed token moves over; one without is
                    // refused when it dials again.
                    if bounded {
                        info!("the iroh client's session reached --max-session, asking it to reconnect");
                    } else {
                        info!("the iroh client's authorization expired, asking it to reconnect");
                    }
                    break Ending::Reconnect;
                }
                live = changed => {
                    if !live {
                        access_changes = None;
                        continue;
                    }
                    deciding = Some(Box::pin(self.decide_again(recheck, expires)));
                }
                decided = async {
                    match deciding.as_mut() {
                        Some(deciding) => deciding.await,
                        None => std::future::pending().await,
                    }
                } => {
                    deciding = None;
                    match decided {
                        Err(ending) => break ending,
                        Ok(now) if earliest(now, pull_expires) != expires => {
                            let now = earliest(now, pull_expires);
                            info!(expires = ?now, "the access changed the session's expiry");
                            expires = now;
                        }
                        Ok(_) => {}
                    }
                }
            }
        };
        if matches!(ending, Ending::Reconnect) {
            let goaway = moq_net::goaway::Goaway::new().with_timeout(Some(DRAIN_DEADLINE));
            match session.goaway(goaway) {
                // The driver closes the session at the deadline, if the client did not.
                Ok(()) => tokio::select! {
                    _ = tokio::time::timeout(DRAIN_DEADLINE + CLOSE_GRACE, &mut run) => {
                        debug!("the drained iroh session ended");
                        return;
                    }
                    () = self.shutdown.cancelled() => {}
                },
                Err(err) => debug!(error = %err, "could not send the GOAWAY"),
            }
        }
        let code = match ending {
            Ending::Close(code) => code,
            Ending::Reconnect => SessionError::Cancel,
        };
        // The driver keeps running, so the session can tell its peer.
        session.abort(code.into());
        if tokio::time::timeout(CLOSE_GRACE, run).await.is_err() {
            warn!(grace = ?CLOSE_GRACE, "iroh session did not close in time");
        }
    }
}

impl IrohSessions {
    /// Makes the decisions in `recheck` again, and returns their earliest expiry.
    ///
    /// A policy that times out leaves the session serving until `current`.
    ///
    /// # Errors
    ///
    /// Returns how to end the session if a decision now rejects it or changed its grant.
    async fn decide_again(&self, recheck: &[Decided], current: Option<SystemTime>) -> Redecided {
        let mut expires = None;
        for decided in recheck {
            let decision = self.decide(&decided.request).await;
            if let Err(rejection) = &decision
                && matches!(rejection.code(), SessionError::Timeout)
            {
                warn!(
                    timeout = ?DECIDE_TIMEOUT,
                    "the policy did not decide the session again in time, keeping it as it is",
                );
                return Ok(current);
            }
            expires = earliest(expires, reauthorized(&decision, &decided.grant)?);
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
    Close(SessionError),
    /// Sends a GOAWAY, so the client dials a new session with the same token.
    Reconnect,
}

/// Returns the new expiry of a session admitted with `admitted`, if its grant is unchanged.
///
/// # Errors
///
/// Returns how to end the session otherwise: a rejection closes it, and any
/// changed grant asks the client to reconnect, so a narrower grant serves at
/// most [`DRAIN_DEADLINE`] more.
fn reauthorized(
    decision: &policy::Decision,
    admitted: &Grant,
) -> Result<Option<SystemTime>, Ending> {
    match decision {
        Err(rejection) => {
            info!(
                reason = rejection.reason(),
                code = %rejection.code(),
                "the access changed and the policy now rejects the session, closing it",
            );
            Err(Ending::Close(rejection.code().clone()))
        }
        Ok(authorization) if authorization.grant != *admitted => {
            info!(
                grant = ?authorization.grant,
                "the access changed the session's grant, asking the client to reconnect",
            );
            Err(Ending::Reconnect)
        }
        Ok(authorization) => Ok(authorization.expires),
    }
}

/// A decision about a live session, made again when the access changes.
struct Decided {
    request: PeerRequest,
    /// The grant the decision gave when the session was admitted.
    grant: Grant,
}

impl Decided {
    /// Creates the decision that `request` made with `grant`.
    fn new(grant: Grant, request: &PeerRequest) -> Self {
        Self {
            request: PeerRequest::new(
                *request.peer(),
                request.request().clone(),
                Event::Reauthorize,
            ),
            grant,
        }
    }
}

/// When an admitted session ends.
struct SessionEnd {
    /// When the decisions that admitted the session expire, `None` for never.
    expires: Option<SystemTime>,
    /// When a session with a credential was admitted, for `--max-session`.
    start: Option<SystemTime>,
    /// When the decision that allowed the pull expires; later decisions never extend it.
    pull_expires: Option<SystemTime>,
}

/// Returns the earlier of two expiries, where `None` is never.
fn earliest(a: Option<SystemTime>, b: Option<SystemTime>) -> Option<SystemTime> {
    [a, b].into_iter().flatten().min()
}

/// An iroh client's session after its handshake, before it runs.
struct Admitted {
    session: moq_net::Session,
    driver: moq_net::Driver,
    end: SessionEnd,
    /// The decisions to make again when the access changes.
    recheck: Vec<Decided>,
    /// Sees the access changes since the session was decided.
    access_changes: watch::Receiver<u64>,
    /// The pull of the ticket the session named, held while the session runs.
    pull: Option<HeldPull>,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A changed grant reconnects the session, a rejection closes it.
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
        let expired = policy::Rejection::new("expired").with_code(SessionError::Expired);
        assert!(matches!(
            reauthorized(&Err(expired), &admitted),
            Err(Ending::Close(SessionError::Expired))
        ));
        assert!(matches!(
            reauthorized(&Err(policy::Rejection::new("gone")), &admitted),
            Err(Ending::Close(SessionError::Unauthorized))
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
    }
}
