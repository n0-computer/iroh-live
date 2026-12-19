//! Sessions from identified clients: iroh nodes, decided by a policy on their endpoint id.
//!
//! moq-relay has no iroh listener, so [`IrohSessions`] accepts iroh sessions
//! and asks a [`Policy`](iroh_live_node::policy::Policy) about each, with the
//! shared rules from [`admission`](crate::admission). moq-relay then serves
//! each session under a lease that the policy's decisions drive.

use std::{pin::Pin, time::SystemTime};

use iroh::{
    EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, RouterBuilder},
};
use iroh_live_node::{
    BroadcastTicket, DECIDE_TIMEOUT, Grant, SessionRequest, SessionSlot, SessionSlots,
    policy::{self, Event, PeerRequest},
};
use moq_auth::lease;
use moq_net::SessionError;
use moq_relay::{auth::Auth, cluster::Cluster};
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    Access,
    admission::{HeldPull, requested_ticket},
    pull::{Client, Pulls},
};

/// The protocol handler that accepts iroh clients' MoQ sessions into the cluster.
///
/// Each session is decided by the iroh policy (see [`Access::set_iroh_policy`]),
/// whose grant bounds what the client publishes and reads. A rejection closes
/// the session. At expiry the session gets a GOAWAY, so the client reconnects
/// with a renewed token or is refused. moq-relay's limits and drain apply as
/// to its own sessions, and [`SessionSlots`] caps how many sessions it holds.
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
    /// The slots of the sessions this handler holds.
    slots: SessionSlots,
    /// Cancelled when the router shuts down or the relay drops, closing every session.
    shutdown: CancellationToken,
}

impl IrohSessions {
    /// Creates the handler for `cluster`, which decides sessions with `access`.
    ///
    /// A session that names a ticket pulls it if `access` lets it, and is
    /// refused if it may not read the ticket's path or would exceed the
    /// [`Limits`](crate::pull::Limits). A session the policy admits past the
    /// caps of `slots` is refused.
    pub(crate) fn new(
        cluster: Cluster,
        auth: Auth,
        pulls: Pulls,
        access: Access,
        slots: SessionSlots,
    ) -> Self {
        Self {
            cluster,
            auth,
            pulls,
            access,
            slots,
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

    /// Mounts this handler on `router` under [`moq_transport_iroh::ALPN`], moq-lite-07.
    pub(crate) fn mount(self, router: RouterBuilder) -> RouterBuilder {
        router.accept(moq_transport_iroh::ALPN, self)
    }

    /// Runs one session until it closes or the media relay shuts down.
    async fn serve(&self, connection: Connection) -> Result<(), AcceptError> {
        let pending = self.slots.pending(&connection);
        let closed = connection.weak_handle().closed();
        // A stopped relay drops a session it was admitting, with its pull, and
        // a client that leaves frees its place at once.
        let admitted = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => {
                debug!("the relay stopped, refusing an iroh client");
                return Err(AcceptError::from_err(moq_net::Error::from(SessionError::Cancel)));
            }
            _ = closed => {
                debug!("the iroh client left during its admission");
                return Ok(());
            }
            admitted = self.admit(connection, pending) => admitted?,
        };
        // No error at the caps, unlike a policy rejection: any client the
        // policy admits can cause one, and the router would warn for each.
        let Some(admitted) = admitted else {
            return Ok(());
        };
        let Admitted {
            slot: _slot,
            handshake,
            scoped,
            lease,
            leased,
            end,
            recheck,
            access_changes,
            pull: _pull,
        } = admitted;
        let (served, ()) = tokio::join!(
            scoped.serve(handshake, None),
            self.hold(lease, leased, end, &recheck, access_changes),
        );
        if let Err(err) = served {
            debug!(error = format_args!("{err:#}"), "iroh session ended");
        }
        Ok(())
    }

    /// Decides an iroh client's session and scopes it to the grant.
    ///
    /// Holds the `pending` place until the caps answer, and returns `None`
    /// for a session refused at them.
    async fn admit(
        &self,
        connection: Connection,
        pending: SessionSlot,
    ) -> Result<Option<Admitted>, AcceptError> {
        let peer = connection.remote_id();
        let transport = moq_transport_iroh::Transport::new(connection.clone())
            .map_err(AcceptError::from_err)?;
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
        let ticket = match requested_ticket(handshake.path(), self.access.areas()) {
            Ok(requested) => requested.map(|(name, ticket)| {
                let at_ticket = PeerRequest::new(
                    peer,
                    session.clone().with_path(ticket.path().as_str()),
                    Event::Connect,
                );
                (at_ticket, name, ticket)
            }),
            Err(err) => {
                info!(error = %err, "refusing an iroh client");
                handshake.close(SessionError::Unauthorized.into());
                return Err(AcceptError::from_err(err));
            }
        };
        let requests = Requests {
            peer,
            ticket,
            dialed: Some(PeerRequest::new(peer, session.clone(), Event::Connect)),
        };
        // Marked seen before deciding, so a change during the decision is not
        // missed.
        let mut access_changes = self.access.changes();
        access_changes.mark_unchanged();
        // Refuse an already-expired decision, or the session would loop on
        // reconnects.
        let decided = self
            .decide_session(&requests, true)
            .await
            .and_then(|decided| {
                if decided
                    .expires
                    .is_some_and(|expires| expires <= SystemTime::now())
                {
                    return Err(policy::Rejection::new("the authorization expired")
                        .with_code(SessionError::Expired));
                }
                Ok(decided)
            });
        let Decided {
            grant: leased,
            expires,
            reads_ticket,
            dialed_admitted,
        } = match decided {
            Ok(decided) => decided,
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
        let admitted = self.slots.admit(&connection);
        drop(pending);
        let slot = match admitted {
            Ok(slot) => slot,
            Err(rejection) => {
                handshake.close(rejection.code().clone().into());
                return Ok(None);
            }
        };
        // A session that presents a credential ends at `--max-session` from now.
        let start = session.presents_credential().then(SystemTime::now);
        let recheck = Requests {
            peer,
            ticket: requests.ticket.as_ref().map(|(at_ticket, name, ticket)| {
                (reauthorize(at_ticket), name.clone(), ticket.clone())
            }),
            dialed: requests
                .dialed
                .as_ref()
                .filter(|_| dialed_admitted)
                .map(reauthorize),
        };
        let mut request = self.auth.request(moq_auth::Transport::Embedded, &path);
        request.identity = Some(peer.to_string());
        let (lease, consumer) = lease::Producer::new(leased.clone());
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
        let pull = match &requests.ticket {
            Some((at_ticket, name, ticket)) => {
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
        let expires = earliest(expires, pull_expires);
        info!(%path, publish = ?leased.publish.path, subscribe = ?leased.subscribe.path, reads_ticket, ?expires, bounded = start.is_some(), "iroh client admitted");
        Ok(Some(Admitted {
            slot,
            handshake,
            scoped,
            lease,
            leased,
            end: SessionEnd {
                expires,
                start,
                pull_expires,
            },
            recheck,
            access_changes,
            pull,
        }))
    }

    /// Asks the session policy about `request` within the decide timeout.
    async fn decide(&self, request: &PeerRequest) -> policy::Decision {
        moq_ext_access::policy::decide_within(&*self.access.iroh_policy(), request, DECIDE_TIMEOUT)
            .await
    }

    /// Decides the session `requests` describe, and returns its lease's grant and earliest expiry.
    ///
    /// With `may_lack_rights`, a ticket's session that the dialed path's
    /// decision rejects gets no rights there instead of being refused. A
    /// grant that publishes above a peer area is refused either way, never
    /// cut and never taken for a rejection there.
    async fn decide_session(
        &self,
        requests: &Requests,
        may_lack_rights: bool,
    ) -> Result<Decided, policy::Rejection> {
        let mut expires = None;
        let mut mounted = None;
        if let Some((request, name, ticket)) = &requests.ticket {
            let mount = self.decide(request).await?;
            self.access
                .cut_publish(Some(&requests.peer), &mount.publish, "")?;
            expires = mount.expires;
            // A session whose ticket cannot be mounted at its name never reads
            // what others publish there.
            if mount.allows_subscribe(ticket.path().as_str()) {
                mounted = Some((name.as_str(), ticket));
            }
        }
        let mut own = Grant::default();
        let mut dialed_admitted = false;
        if let Some(request) = &requests.dialed {
            match self.decide(request).await {
                Ok(decided) => {
                    expires = earliest(expires, decided.expires);
                    own = decided;
                    dialed_admitted = true;
                }
                Err(rejection) if may_lack_rights && requests.ticket.is_some() => debug!(
                    reason = rejection.reason(),
                    "the ticket's session gets no rights at the dialed path"
                ),
                Err(rejection) => return Err(rejection),
            }
        }
        Ok(Decided {
            grant: leased_grant(&self.access, &own, requests.peer, mounted)?,
            expires,
            reads_ticket: mounted.is_some(),
            dialed_admitted,
        })
    }

    /// Holds an admitted session's `lease` until the session ends, rechecking it on each access change.
    ///
    /// On an access change the decisions in `recheck` are made again and their
    /// earliest expiry, capped by the pull's, becomes the new end. A grant
    /// narrower than `admitted` applies in place at once, and a wider one asks
    /// the session to reconnect, as does its end. A rejection revokes the lease.
    async fn hold(
        &self,
        lease: lease::Producer,
        admitted: moq_auth::Grant,
        end: SessionEnd,
        recheck: &Requests,
        access_changes: watch::Receiver<u64>,
    ) {
        let SessionEnd {
            mut expires,
            start,
            pull_expires,
        } = end;
        let mut access_changes = Some(access_changes);
        let mut current = admitted.clone();
        // Runs beside the deadline and the shutdown, so a slow policy delays
        // neither. A newer change replaces it.
        let mut deciding: Option<Deciding<'_>> = None;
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
                    deciding = Some(Box::pin(self.decide_session(recheck, false)));
                }
                decided = async {
                    match deciding.as_mut() {
                        Some(deciding) => deciding.await,
                        None => std::future::pending().await,
                    }
                } => {
                    deciding = None;
                    let redecided = match redecided(decided) {
                        Err(reason) => break reason,
                        Ok(None) => continue,
                        Ok(Some(redecided)) => redecided,
                    };
                    let now = earliest(redecided.expires, pull_expires);
                    if now != expires {
                        info!(expires = ?now, "the access changed the session's expiry");
                        expires = now;
                    }
                    if redecided.grant == current {
                        debug!("the access changed, and the session's grant did not");
                    } else if widens(&admitted, &redecided.grant) {
                        info!(grant = ?redecided.grant, "the access widened the session's grant, asking the client to reconnect");
                        break lease::Reason::Reconnect;
                    } else {
                        info!(grant = ?redecided.grant, "the access narrowed the session's grant, applying it now");
                        lease.update(redecided.grant.clone());
                        current = redecided.grant;
                    }
                }
            }
        };
        lease.revoke(reason);
    }
}

/// A session's decisions being made again.
type Deciding<'a> = Pin<Box<dyn Future<Output = Result<Decided, policy::Rejection>> + Send + 'a>>;

/// A session's decisions: the lease's grant and when the decisions expire.
struct Decided {
    grant: moq_auth::Grant,
    expires: Option<SystemTime>,
    /// Whether the session reads, and so mounts, the ticket it named.
    reads_ticket: bool,
    /// Whether the decision at the dialed path admitted the session.
    dialed_admitted: bool,
}

/// Returns a decision made again, or `None` if the policy timed out.
///
/// # Errors
///
/// Returns why the lease ends if the policy rejects the session.
fn redecided<T>(decision: Result<T, policy::Rejection>) -> Result<Option<T>, lease::Reason> {
    match decision {
        Err(rejection) if matches!(rejection.code(), SessionError::Timeout) => {
            warn!(
                timeout = ?DECIDE_TIMEOUT,
                "the policy did not decide the session again in time, keeping it as it is",
            );
            Ok(None)
        }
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
        Ok(decided) => Ok(Some(decided)),
    }
}

/// Returns the lease's grant for a session that `grant` admits, reading `mounted` at its name.
///
/// Inside a peer area the client publishes only at its spot, where `grant`
/// reaches it. `grant` holds absolute paths, as the credential names them
/// whatever path the client dialed, so a room is in it only where the
/// credential names the room.
///
/// # Errors
///
/// Rejects a grant that publishes above a peer area.
pub(crate) fn leased_grant(
    access: &Access,
    grant: &Grant,
    peer: EndpointId,
    mounted: Option<(&str, &BroadcastTicket)>,
) -> Result<moq_auth::Grant, policy::Rejection> {
    let publish = access.cut_publish(Some(&peer), &grant.publish, "")?;
    let mut leased = moq_auth::Grant::new(publish, grant.subscribe.clone());
    leased.root = Some(String::new());
    if let Some((name, ticket)) = mounted {
        crate::pull::mount(&mut leased, name, ticket);
    }
    Ok(leased)
}

/// Reports whether `grant` reaches past `admitted`, which bounds the session's origins.
///
/// A mount `grant` drops does not widen it; moq-relay closes the session then.
fn widens(admitted: &moq_auth::Grant, grant: &moq_auth::Grant) -> bool {
    !admitted.publish.path.covers(&grant.publish.path)
        || !admitted.subscribe.path.covers(&grant.subscribe.path)
        || grant
            .mounts
            .iter()
            .any(|(at, target)| admitted.mounts.get(at) != Some(target))
}

/// The requests a session is decided on, at admission and again on each access change.
struct Requests {
    peer: EndpointId,
    /// The request at the ticket's path, the ticket's name and the ticket, for a session that names one.
    ticket: Option<(PeerRequest, String, BroadcastTicket)>,
    /// The request at the dialed path, unless a ticket's session was admitted without its rights.
    dialed: Option<PeerRequest>,
}

/// Returns `request` as the access change that decides it again.
fn reauthorize(request: &PeerRequest) -> PeerRequest {
    PeerRequest::new(
        *request.peer(),
        request.request().clone(),
        Event::Reauthorize,
    )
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
    /// The session's slot, held until it ends.
    slot: SessionSlot,
    handshake: moq_net::server::Handshake,
    /// The session's origins and limits, scoped to its lease.
    scoped: moq_relay::cluster::Admitted,
    /// Drives the session's grant: revoked to end it.
    lease: lease::Producer,
    /// The lease's grant at admission, which bounds the session's origins.
    leased: moq_auth::Grant,
    end: SessionEnd,
    /// What to decide again when the access changes.
    recheck: Requests,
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

    use moq_net::Prefix;

    use super::*;

    fn leased(publish: &[&str], subscribe: &[&str]) -> moq_auth::Grant {
        let prefixes = |list: &[&str]| -> moq_net::Prefixes {
            list.iter().map(|p| p.parse::<Prefix>().unwrap()).collect()
        };
        moq_auth::Grant::new(prefixes(publish), prefixes(subscribe))
    }

    #[test]
    fn a_narrower_grant_does_not_widen_and_a_wider_one_does() {
        let admitted = leased(&["studio"], &["live", "rooms"]);
        assert!(!widens(&admitted, &admitted));
        assert!(!widens(&admitted, &leased(&[], &["live"])));
        assert!(!widens(&admitted, &leased(&["studio/a"], &["live/x"])));
        assert!(widens(&admitted, &leased(&["studio", "other"], &["live"])));
        assert!(widens(&admitted, &leased(&["studio"], &[""])));
        let mut mounted = admitted.clone();
        mounted.mounts.insert("cam".into(), "live/peer/cam".into());
        assert!(widens(&admitted, &mounted));
        assert!(!widens(&mounted, &admitted));
    }

    #[test]
    fn a_rejection_revokes_with_its_reason_and_a_timeout_keeps_the_session() {
        let expired = policy::Rejection::new("expired").with_code(SessionError::Expired);
        assert!(matches!(
            redecided::<()>(Err(expired)),
            Err(lease::Reason::Expired)
        ));
        assert!(matches!(
            redecided::<()>(Err(policy::Rejection::new("gone"))),
            Err(lease::Reason::Refused)
        ));
        let timeout = policy::Rejection::new("slow").with_code(SessionError::Timeout);
        assert!(matches!(redecided::<()>(Err(timeout)), Ok(None)));
        let soon = SystemTime::now() + Duration::from_secs(60);
        let decision = Ok(Grant::subscribe_only().with_expires(soon));
        assert_eq!(
            redecided(decision).ok().flatten().and_then(|a| a.expires),
            Some(soon)
        );
    }
}
