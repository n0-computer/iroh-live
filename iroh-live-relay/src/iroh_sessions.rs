//! Sessions from identified clients: iroh nodes, decided by a policy on their endpoint id.
//!
//! moq-relay has no iroh listener, so [`IrohSessions`] accepts iroh sessions
//! and asks a [`Policy`](iroh_live_node::policy::Policy) about each, with the
//! shared rules from [`admission`](crate::admission). moq-relay then serves
//! each session under a lease that the policy's decisions drive.

use std::{pin::Pin, time::SystemTime};

use iroh::{
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, RouterBuilder},
};
use iroh_live_node::{
    BroadcastTicket, DECIDE_TIMEOUT, Grant, SessionRequest,
    policy::{self, Authorization, Event, PeerRequest},
};
use moq_auth::lease;
use moq_net::{Prefix, SessionError};
use moq_relay::{auth::Auth, cluster::Cluster};
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    Access,
    admission::{HeldPull, requested_ticket},
    paths,
    pull::{Client, Pulls},
};

/// The protocol handler that accepts iroh clients' MoQ sessions into the cluster.
///
/// Each session is decided by the iroh policy (see [`Access::set_iroh_policy`]),
/// whose grant bounds what the client publishes and reads. A rejection closes
/// the session. At expiry the session gets a GOAWAY, so the client reconnects
/// with a renewed token or is refused. moq-relay's limits and drain apply as
/// to its own sessions.
#[derive(Clone, derive_more::Debug)]
pub(crate) struct IrohSessions {
    #[debug(skip)]
    cluster: Cluster,
    /// Builds the request each session is scoped for.
    #[debug(skip)]
    auth: Auth,
    /// Pulls the broadcasts that sessions name by ticket.
    pulls: Pulls,
    access: Access,
    /// Cancelled when the router shuts down or the relay drops, closing every session.
    shutdown: CancellationToken,
}

impl IrohSessions {
    /// Creates the handler for `cluster`, which decides sessions with `access`.
    ///
    /// A session that names a ticket pulls it if `access` lets it, and is
    /// refused if it may not read the ticket's path or would exceed the
    /// [`Limits`](crate::pull::Limits).
    pub(crate) fn new(cluster: Cluster, auth: Auth, pulls: Pulls, access: Access) -> Self {
        Self {
            cluster,
            auth,
            pulls,
            access,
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
            handshake,
            scoped,
            lease,
            end,
            recheck,
            access_changes,
            pull: _pull,
        } = admitted;
        let (served, ()) = tokio::join!(
            scoped.serve(handshake, None),
            self.hold(lease, end, &recheck, access_changes),
        );
        if let Err(err) = served {
            debug!(error = format_args!("{err:#}"), "iroh session ended");
        }
        Ok(())
    }

    /// Decides an iroh client's session and scopes it to the grant.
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
        let grant = &authorization.grant;
        // Under the owned roots the client publishes only at its own paths.
        let own_publish = paths::own_publish(&grant.publish, "", Some(peer));
        let mut leased = moq_auth::Grant::new(own_publish.clone(), grant.subscribe.clone());
        leased.root = Some(String::new());
        // The ticket's broadcast at its name, if the decision at the ticket's
        // path allows it. A session whose ticket cannot be mounted there is
        // refused, so it never reads what others publish at the name.
        if let Some((name, ticket, _)) = &requested
            && reads_ticket
            && let Ok(alias) = name.parse::<Prefix>()
        {
            leased.subscribe.path.extend([alias]);
            leased
                .mounts
                .insert(name.clone(), ticket.path().to_string());
        }
        // Under --auth-url moq-relay's admissions go to the auth server, which
        // never decides iroh clients.
        let mut request = self.auth.request(moq_auth::Transport::Embedded, &path);
        request.identity = Some(peer.to_string());
        let (lease, consumer) = lease::Producer::new(leased);
        let scoped = moq_relay::auth::Lease::new(&path, consumer)
            .and_then(|consumer| self.cluster.scope(consumer, &request));
        let scoped = match scoped {
            Ok(scoped) => scoped,
            Err(err) => {
                info!(error = %err, "refusing an iroh client its grant cannot scope");
                handshake.close(SessionError::Unauthorized.into());
                return Err(AcceptError::from_err(err));
            }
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
        // A lease without an auth server answers a token presented in band
        // with AUTH_ERROR (unsupported). A client with a renewed token presents
        // it on the redial that the expiry's GOAWAY asks for.
        // The session also ends with the decision that allowed its pull.
        let pull_expires = pull.as_ref().and_then(|pull| pull.expires);
        let expires = earliest(authorization.expires, pull_expires);
        info!(%path, grant = ?authorization.grant, publish = ?own_publish, reads_ticket, ?expires, bounded = start.is_some(), "iroh client admitted");
        Ok(Admitted {
            handshake,
            scoped,
            lease,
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

    /// Holds an admitted session's `lease` until the session ends, rechecking it on each access change.
    ///
    /// On an access change the decisions in `recheck` are made again and their
    /// earliest expiry, capped by the pull's, becomes the new end. At its end
    /// the lease asks the session to reconnect, and a rejection revokes it.
    async fn hold(
        &self,
        lease: lease::Producer,
        end: SessionEnd,
        recheck: &[Decided],
        access_changes: watch::Receiver<u64>,
    ) {
        let SessionEnd {
            mut expires,
            start,
            pull_expires,
        } = end;
        let mut access_changes = (!recheck.is_empty()).then_some(access_changes);
        // Runs beside the deadline and the shutdown, so a slow policy delays
        // neither. A newer change replaces it.
        let mut deciding: Option<Pin<Box<dyn Future<Output = Redecided> + Send + '_>>> = None;
        let reason = loop {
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
                _ = lease.closed() => return,
                () = self.shutdown.cancelled() => break lease::Reason::Shutdown,
                () = until(deadline) => {
                    // A client with a renewed token moves over; one without is
                    // refused when it dials again.
                    if bounded {
                        info!("the iroh client's session reached --max-session, asking it to reconnect");
                    } else {
                        info!("the iroh client's authorization expired, asking it to reconnect");
                    }
                    break lease::Reason::Reconnect;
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
                        Err(reason) => break reason,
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
        lease.revoke(reason);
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

/// A live session's decisions made again: until when it serves, or why its lease ends.
type Redecided = Result<Option<SystemTime>, lease::Reason>;

/// Returns the new expiry of a session admitted with `admitted`, if its grant is unchanged.
///
/// # Errors
///
/// Returns why the lease ends otherwise: a rejection revokes it, and any
/// changed grant asks the client to reconnect, so a narrower grant serves
/// until moq-relay's drain timeout at most.
fn reauthorized(decision: &policy::Decision, admitted: &Grant) -> Redecided {
    match decision {
        Err(rejection) => {
            info!(
                reason = rejection.reason(),
                code = %rejection.code(),
                "the access changed and the policy now rejects the session, closing it",
            );
            Err(match rejection.code() {
                SessionError::Expired => lease::Reason::Expired,
                _ => lease::Reason::Refused,
            })
        }
        Ok(authorization) if authorization.grant != *admitted => {
            info!(
                grant = ?authorization.grant,
                "the access changed the session's grant, asking the client to reconnect",
            );
            Err(lease::Reason::Reconnect)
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

/// An iroh client's session as admitted, before moq-relay answers its handshake.
struct Admitted {
    handshake: moq_net::server::Handshake,
    /// The session's origins and limits, scoped to its lease.
    scoped: moq_relay::cluster::Admitted,
    /// Drives the session's grant: revoked to end it.
    lease: lease::Producer,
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
    use std::time::Duration;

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
                Err(lease::Reason::Reconnect)
            ));
        }
        // A narrower grant is not a refusal, since the token still verifies.
        assert!(matches!(
            reauthorized(&decided(&admitted), &wider),
            Err(lease::Reason::Reconnect)
        ));
        assert!(matches!(
            reauthorized(&decided(&admitted), &admitted),
            Ok(None)
        ));
        let expired = policy::Rejection::new("expired").with_code(SessionError::Expired);
        assert!(matches!(
            reauthorized(&Err(expired), &admitted),
            Err(lease::Reason::Expired)
        ));
        assert!(matches!(
            reauthorized(&Err(policy::Rejection::new("gone")), &admitted),
            Err(lease::Reason::Refused)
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
