//! Sessions from identified clients: iroh nodes, decided by a policy on their endpoint id.
//!
//! moq-tokio's server has no iroh backend, and an iroh session's auth request
//! would carry no peer identity anyway. So the media relay accepts iroh sessions
//! itself with [`IrohSessions`], and asks a
//! [`Policy`](iroh_live_node::policy::Policy) about each. On an open relay,
//! [`relay_policy`](crate::paths::relay_policy) lets each client publish only
//! at its own paths. Unidentified clients come in through moq-relay's server,
//! and [`unidentified_open_grant`] keeps them to names under [`ANON`] there.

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
    policy::{self, Authorization, DynPolicy, Event, PeerRequest},
};
use moq_net::{Prefix, Prefixes};
use moq_relay::cluster::Cluster;
use n0_error::e;
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    Access, Error,
    access::session_end,
    paths,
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
/// what the client publishes into the cluster and what it reads from it.
/// When the authorization expires the session gets a GOAWAY, so a client
/// that renewed its token reconnects with it, and one that did not is
/// refused as expired.
#[derive(Clone, derive_more::Debug)]
pub(crate) struct IrohSessions {
    #[debug(skip)]
    cluster: Cluster,
    /// Pulls the broadcasts that sessions name by ticket.
    pulls: Pulls,
    access: Access,
    /// Cancelled when the router shuts down or the owning relay drops, which closes every session.
    shutdown: CancellationToken,
}

impl IrohSessions {
    /// Creates the handler for `cluster`, which decides sessions with `access`.
    ///
    /// A session that names a ticket in its path pulls the ticket's
    /// broadcast, as an unidentified client's does, if `pulls` let it. A session that may
    /// not pull, or would exceed the pulls' [`Limits`](crate::pull::Limits),
    /// is refused.
    pub(crate) fn new(cluster: Cluster, pulls: Pulls, access: Access) -> Self {
        Self {
            cluster,
            pulls,
            access,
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
            pull_expires,
        } = admitted;
        // Held while the session runs.
        let _pull = pull.map(|(pull, name)| crate::hold_pull(pull, name));
        let end = SessionEnd {
            expires,
            bound,
            pull_expires,
        };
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
        // A decision that expired already is refused here, or the session
        // would be asked to reconnect as soon as it ran, again and again.
        let admitted = admitted.and_then(|(authorization, reads_ticket, decided)| {
            if authorization
                .expires
                .is_some_and(|expires| expires <= SystemTime::now())
            {
                return Err(policy::Rejection::new("the authorization expired")
                    .with_code(moq_net::Error::Expired));
            }
            Ok((authorization, reads_ticket, decided))
        });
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
                    Ok(pull) => pull.map(|(pull, expires)| (pull, name.clone(), expires)),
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
        // Whatever the policy granted, the client publishes under the owned
        // roots only at its own paths, where viewers take it for itself.
        let own_publish = paths::own_publish(&grant.publish, "", Some(peer));
        // An empty half of the grant scopes to nothing, which moq refuses, so
        // the session then gets no origin for it.
        let publish = (!own_publish.is_empty())
            .then(|| self.cluster.origin.scope("", &own_publish))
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
        // The session ends with the decision that allowed its pull, too.
        let pull_expires = pull.as_ref().and_then(|(_, _, expires)| *expires);
        let expires = earliest(authorization.expires, pull_expires);
        let pull = pull.map(|(pull, name, _)| (pull, name));
        info!(%path, grant = ?authorization.grant, publish = ?own_publish, reads_ticket, ?expires, ?bound, "iroh client admitted");
        Ok(Admitted {
            session,
            driver,
            expires,
            bound,
            recheck,
            access_changes,
            pull,
            pull_expires,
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

    /// Runs an admitted session until it ends, reaches its `end`, or the media relay shuts down.
    ///
    /// When the access changes, the decisions in `recheck` are made again,
    /// and their earliest expiry, capped by the pull's, replaces the
    /// authorization's. A session that reaches its end is asked to reconnect.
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
            bound,
            pull_expires,
        } = end;
        let run = moq_net::time::run(driver);
        tokio::pin!(run);
        let mut access_changes = (!recheck.is_empty()).then_some(access_changes);
        // The decision made again on an access change. It runs beside the
        // driver, so a slow policy never stalls the session, and a newer
        // change replaces it.
        let mut deciding: Option<Pin<Box<dyn Future<Output = Redecided> + Send + '_>>> = None;
        let ending = loop {
            let (deadline, bounded) = session_end(expires, bound);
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
                () = self.shutdown.cancelled() => break Ending::Close(moq_net::Error::Cancel),
                () = until(deadline) => {
                    // Asked to reconnect either way: a client that renewed its
                    // token moves to a new session with it, and one that did
                    // not is refused as expired when it dials again.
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
            Ending::Reconnect => moq_net::Error::Cancel,
        };
        // The driver keeps running, so the session can tell its peer.
        session.abort(code);
        if tokio::time::timeout(CLOSE_GRACE, run).await.is_err() {
            warn!(grace = ?CLOSE_GRACE, "iroh session did not close in time");
        }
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

/// When an admitted session ends.
struct SessionEnd {
    /// When the decisions that admitted the session expire, `None` for never.
    expires: Option<SystemTime>,
    /// When the session reaches the relay's `--max-session`, if it presented a credential.
    bound: Option<SystemTime>,
    /// When the decision that allowed the session's pull expires, which no later decision extends.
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
    /// When the decision that allowed the pull expires, `None` for never or no pull.
    pull_expires: Option<SystemTime>,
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

/// The prefix an unidentified client without a token publishes under, as moq-relay's
/// anonymous rules name it.
pub(crate) const ANON: &str = "anon";

/// Returns the grant on an open relay for an unidentified client that dialed `path`: subscribe anywhere, publish under [`ANON`].
///
/// The rule is rooted at `/` and reduced to the dialed path, as moq-relay does
/// with its public rules. The grant itself is rooted at the dialed path, so
/// granting the unreduced rule would let a client that dials `/live/<id>`
/// publish beneath it. [`ANON`] keeps such a client out of `live/` and `rooms/`,
/// whose paths name an iroh publisher.
///
/// # Errors
///
/// Returns an error if `path` is not a valid path.
pub(crate) fn unidentified_open_grant(path: &str) -> Result<moq_auth::Grant, moq_auth::Error> {
    let rules = unidentified_open_rules();
    let rule = moq_auth::Claims::default()
        .with_publish(rules.publish)
        .with_subscribe(rules.subscribe);
    let permissions = rule.authorize(path)?;
    Ok(moq_auth::Grant::new(
        permissions.publish,
        permissions.subscribe,
    ))
}

/// Returns what an unidentified client may do on an open relay, rooted at `/`.
///
/// It may subscribe anywhere and publish under [`ANON`].
pub(crate) fn unidentified_open_rules() -> moq_auth::Permissions {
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
    if !paths::owns(&ticket) {
        return Err(e!(Error::NotOwner {
            path: ticket.path().clone(),
            peer: ticket.peer(),
        }));
    }
    Ok(Some((name, ticket)))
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
                .extend(paths::own_paths(*request.peer()).iter().cloned());
        }
        Ok(grant.into())
    }))
}

#[cfg(test)]
mod tests {
    use iroh_live_node::{layout::LiveLayout, policy::Policy};

    use super::*;
    use crate::paths::relay_policy;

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

    /// Returns whether [`unidentified_open_grant`] lets a browser at the root publish at `path`.
    fn a_browser_may_publish(path: &str) -> bool {
        unidentified_open_grant("/")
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
    fn a_unidentified_open_grant_is_reduced_to_the_dialed_path() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        for dialed in [
            format!("/live/{peer}"),
            format!("/rooms/{peer}/topic"),
            "/live".to_owned(),
            "/hello".to_owned(),
        ] {
            let grant = unidentified_open_grant(&dialed).expect("a grant");
            assert!(
                !grant.publish.path.matches("cam"),
                "a browser at {dialed} may publish cam beneath it"
            );
            assert!(grant.subscribe.path.matches("cam"), "{dialed}");
        }
        // A path under the anonymous prefix may be published at and beneath.
        let grant = unidentified_open_grant("/anon/hello").expect("a grant");
        assert!(grant.publish.path.matches(""));
        assert!(grant.publish.path.matches("cam"));
        let grant = unidentified_open_grant("/anon").expect("a grant");
        assert!(grant.publish.path.matches("cam"));
    }

    /// A browser that dials a ticket reads it, and publishes nothing beneath it.
    #[test]
    fn a_browser_at_a_ticket_path_publishes_nothing() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let path = LiveLayout::default().path(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, path);
        let grant = unidentified_open_grant(&format!("/{ticket}")).expect("a grant");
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
