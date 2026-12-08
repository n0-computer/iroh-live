//! Sessions from unidentified clients: browsers and native moq clients, which moq-relay admits.
//!
//! moq-relay hands every session it accepts, and every request to its HTTP
//! routes, to [`admit`] as an admission. This adapter reads the session's
//! credential from the request, has [`Access::decide_unidentified`] decide
//! it, mounts and pulls a ticket the session named, and holds the grant on
//! a lease that it updates or revokes as the access changes. The rules
//! themselves live in [`admission`](crate::admission).
//!
//! TODO(upstream): with a verified identity on `moq_auth::Request`, iroh
//! sessions could come through these admissions too, and moq-relay's
//! session supervision could replace the iroh handler's own session control.

use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::SystemTime,
};

use iroh_live_node::{
    SessionRequest,
    policy::{Event, Rejection},
};
use moq_auth::lease;
use moq_relay::auth::{Admission, Admissions};
use n0_future::task::JoinSet;
use tokio::sync::watch;
use tracing::{Instrument, debug, info, info_span};

use crate::{
    Access,
    access::is_loopback,
    admission::{HeldPull, requested_ticket},
    pull::{self, Pulls},
    watched::unavailable,
};

/// Answers moq-relay's admissions until moq-relay drops its auth.
///
/// The same admissions cover WebTransport and raw QUIC sessions and
/// moq-relay's HTTP routes, `/announced` and `/fetch`, so all get the same
/// rules.
///
/// A session whose path names a ticket reads the ticket's broadcast at that
/// name, and is decided at the broadcast's path, so its token must reach that
/// path. It holds a pull of the broadcast while it runs, if
/// [`Access::pull_ticket`] lets it. A session that reads the ticket's path but
/// may not pull reads what the publisher pushed there.
///
/// A token a session presents in band later is bounded by `--max-session`
/// from the session's first admission, so renewing it never extends the
/// session.
pub(crate) async fn admit(mut admissions: Admissions, pulls: Pulls, access: Access) {
    // The tasks that hold the leases, each with its session's start, which
    // it releases when it ends or panics.
    let mut held = JoinSet::new();
    let mut starts = Starts::default();
    loop {
        let admission = tokio::select! {
            admission = admissions.next() => match admission {
                Some(admission) => admission,
                None => break,
            },
            Some(_) = held.join_next(), if !held.is_empty() => continue,
        };
        let attached = admission.attached();
        let id = admission.request.id.clone();
        let start = starts.start(&id, attached, SystemTime::now());
        // Each admission logs how the client reached the relay.
        let span = info_span!(
            "unidentified_client",
            transport = ?admission.request.transport,
            alpn = admission.request.alpn.as_deref(),
            implementation = admission.request.implementation.as_deref(),
            remote = ?admission.request.remote,
        );
        // Marked seen before the decision, so a key change during it is not
        // missed.
        let mut changes = access.changes();
        changes.mark_unchanged();
        let admitted = admit_one(&admission, &pulls, &access, *start)
            .instrument(span.clone())
            .await;
        let Admitted {
            grant,
            recheck,
            pull,
        } = match admitted {
            Ok(admitted) => admitted,
            Err(err) => {
                info!(parent: &span, path = %admission.request.path, error = %err, "refusing an unidentified client");
                admission.refuse(err);
                continue;
            }
        };
        // The lease ends with the session, and the pull's claim with it.
        let (lease, consumer) = lease::Producer::new(grant);
        admission.grant(consumer);
        starts.hold(id, &start);
        let access = access.clone();
        held.spawn(
            async move {
                let _start = start;
                hold_lease(lease, recheck, pull, &access, changes).await;
            }
            .instrument(span),
        );
    }
}

/// When each live session was first admitted, held by the tasks of its credentials' leases.
///
/// A session's start stays while any of its credentials holds a lease, its
/// first one or one it presented in band, so renewing a token never
/// extends the session, not even once the first credential is revoked.
#[derive(Debug, Default)]
struct Starts(HashMap<String, Weak<SystemTime>>);

impl Starts {
    /// Returns when the session `id` started, for an admission at `now`.
    ///
    /// An `attached` admission belongs to a session admitted before, and
    /// takes its start. One for a session not held here starts now.
    fn start(&self, id: &str, attached: bool, now: SystemTime) -> Arc<SystemTime> {
        match self.0.get(id).and_then(Weak::upgrade) {
            Some(start) if attached => start,
            _ => {
                if attached {
                    debug!(
                        "an attached admission for a session not admitted here, bounding it from now"
                    );
                }
                Arc::new(now)
            }
        }
    }

    /// Records the `start` of the session `id`, which lasts while a lease's task holds it.
    fn hold(&mut self, id: String, start: &Arc<SystemTime>) {
        self.0.retain(|_, start| start.strong_count() > 0);
        self.0.entry(id).or_insert_with(|| Arc::downgrade(start));
    }
}

/// An unidentified client's session as admitted, before its lease is held.
struct Admitted {
    grant: moq_auth::Grant,
    recheck: Recheck,
    pull: Option<HeldPull>,
}

/// What an unidentified client's session is decided on again when the access changes.
struct Recheck {
    /// The session's path and credential.
    session: SessionRequest,
    /// The path the session is decided at: the ticket's broadcast, or the dialed path.
    decided_at: String,
    /// The broadcast a ticket's session reads at its root.
    mount: Option<String>,
    /// When the session was first admitted, which `--max-session` runs from.
    start: SystemTime,
    /// The decision that admitted the session, before the mount and the session's end.
    decided: moq_auth::Grant,
}

impl Recheck {
    /// Reports whether `decided` lets a ticket's session read the ticket's broadcast, which is the grant's root since it was decided at the broadcast's path.
    ///
    /// A session that names no ticket reads none.
    fn reads_ticket(&self, decided: &moq_auth::Grant) -> bool {
        self.mount.is_some() && decided.subscribe.path.matches("")
    }

    /// Returns the lease's grant for `decided`: with the ticket's mount, and ending at the session's end.
    fn grant(
        &self,
        access: &Access,
        mut decided: moq_auth::Grant,
    ) -> Result<moq_auth::Grant, String> {
        if let Some(mount) = &self.mount {
            decided.mounts.insert(String::new(), mount.clone());
        }
        if self.session.presents_credential() {
            let expires = decided.expires.map(SystemTime::from);
            let (end, _) = access.session_end(expires, self.start);
            decided.expires = end
                .map(TryInto::try_into)
                .transpose()
                .map_err(|_| "the session's expiry is out of range".to_owned())?;
        }
        Ok(decided)
    }
}

/// Decides one admission, and starts the pull of a ticket it names.
async fn admit_one(
    admission: &Admission,
    pulls: &Pulls,
    access: &Access,
    start: SystemTime,
) -> Result<Admitted, moq_relay::auth::Error> {
    let forbidden = moq_relay::auth::Error::Forbidden;
    let request = &admission.request;
    let attached = admission.attached();
    let requested = requested_ticket(&request.path).map_err(|err| forbidden(err.to_string()))?;
    let session = session_of(request, attached).map_err(forbidden)?;
    if session.presents_credential() {
        check_cleartext_token(request, access.cleartext_tokens).map_err(forbidden)?;
    }
    // A ticket's session reads the ticket's broadcast at its root, so it is
    // decided where that broadcast lives.
    let decided_at = match &requested {
        Some((_, ticket)) => format!("/{}", ticket.path()),
        None => request.path.clone(),
    };
    let decided = access
        .decide_unidentified(&session, &decided_at, Event::Connect)
        .map_err(auth_error)?;
    let recheck = Recheck {
        session,
        decided_at,
        mount: requested
            .as_ref()
            .map(|(_, ticket)| ticket.path().to_string()),
        start,
        decided,
    };
    let grant = recheck
        .grant(access, recheck.decided.clone())
        .map_err(forbidden)?;
    let mut pull = None;
    match requested {
        // An attached admission verifies a token for a session already held,
        // which holds the pull already.
        Some((name, ticket)) if !attached => {
            debug!(path = %request.path, "admitting a ticket's session");
            // Whether the session may read the ticket's broadcast, which is
            // the grant's root since it was decided at the broadcast's path.
            let reads_ticket = recheck.reads_ticket(&recheck.decided);
            let client = pull::Client::from_addr(request.remote);
            // No pull request: an unidentified client presents a JWT at
            // most, which never pulls, so its pull has no expiry of its own.
            pull = access
                .pull_ticket(pulls, client, name, &ticket, reads_ticket, None)
                .await
                .map_err(|err| forbidden(err.to_string()))?;
        }
        _ => debug!(path = %request.path, attached, "admitting a session"),
    }
    Ok(Admitted {
        grant,
        recheck,
        pull,
    })
}

/// Holds an unidentified client's `lease` until the session ends, deciding it again on each access change.
///
/// A decision that refuses the session now revokes the lease, such as for a
/// token that the keys no longer verify. One that grants something else
/// updates the lease, which moq-relay applies to the live session, and
/// drops the session's `pull` once it no longer reads the ticket.
async fn hold_lease(
    lease: lease::Producer,
    mut recheck: Recheck,
    mut pull: Option<HeldPull>,
    access: &Access,
    mut changes: watch::Receiver<u64>,
) {
    let mut watching = true;
    loop {
        let changed = tokio::select! {
            _ = lease.closed() => return,
            changed = changes.changed(), if watching => changed,
        };
        if changed.is_err() {
            watching = false;
            continue;
        }
        let decided = access
            .decide_unidentified(&recheck.session, &recheck.decided_at, Event::Reauthorize)
            .map_err(|rejection| rejection.reason().to_owned())
            .and_then(|decided| {
                let grant = recheck.grant(access, decided.clone())?;
                Ok((decided, grant))
            });
        match decided {
            Ok((decided, _)) if decided == recheck.decided => {}
            Ok((decided, grant)) => {
                info!(path = %recheck.decided_at, "the access changed an unidentified client's grant, updating it");
                if pull.is_some() && !recheck.reads_ticket(&decided) {
                    info!(path = %recheck.decided_at, "the session no longer reads the ticket, dropping its pull");
                    pull = None;
                }
                recheck.decided = decided;
                lease.update(grant);
            }
            Err(reason) => {
                info!(path = %recheck.decided_at, %reason, "the access now refuses an unidentified client, revoking its grant");
                lease.revoke(lease::Reason::Refused);
                return;
            }
        }
    }
}

/// Returns the session an unidentified client's `request` asks for.
///
/// An `attached` admission verifies a credential for a session already held.
/// moq-relay then leaves the connection's query as dialed, which may still
/// hold the first token, and puts the new one in `token`. The query is
/// dropped, so the session presents the new token alone rather than two.
///
/// # Errors
///
/// Fails for an attached admission without a token, which would otherwise
/// be decided as a session without a credential.
fn session_of(request: &moq_auth::Request, attached: bool) -> Result<SessionRequest, String> {
    let token = request
        .token
        .as_ref()
        .map(|token| (token.kind, token.value.as_slice()));
    if attached && token.is_none() {
        return Err("an attached admission presents no token".to_owned());
    }
    let target = match (&request.query, attached) {
        (Some(query), false) => format!("{}?{query}", request.path),
        _ => request.path.clone(),
    };
    Ok(SessionRequest::from_setup(&target, token))
}

/// Refuses a credential that a WebSocket session from another machine presents, unless `anywhere`.
///
/// The HTTP port speaks plain HTTP, so such a session's `ws://` URL or SETUP
/// carried the token across the network in clear. A TLS proxy on the same
/// machine reaches the relay from loopback, so its `wss://` sessions pass.
/// `--websocket on` sets `anywhere`, for a TLS proxy on another machine.
///
/// # Errors
///
/// Fails for a WebSocket session whose peer is not on loopback, or unknown.
fn check_cleartext_token(request: &moq_auth::Request, anywhere: bool) -> Result<(), String> {
    let local = request
        .remote
        .is_some_and(|remote| is_loopback(remote.ip()));
    if request.transport != moq_auth::Transport::WebSocket || anywhere || local {
        return Ok(());
    }
    Err(
        "a token over ws:// from another machine crossed the network in clear; \
         open the page over https"
            .to_owned(),
    )
}

/// Returns moq-relay's error for `rejection`: unavailable while the relay cannot verify tokens, forbidden otherwise.
fn auth_error(rejection: Rejection) -> moq_relay::auth::Error {
    let reason = rejection.reason().to_owned();
    if matches!(
        (rejection.code(), unavailable()),
        (moq_net::Error::Session(code), moq_net::Error::Session(unavailable)) if *code == unavailable
    ) {
        moq_relay::auth::Error::Unavailable(reason)
    } else {
        moq_relay::auth::Error::Forbidden(reason)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Returns a request at `/` with `query`, and a SETUP token `setup` if set.
    fn request(query: Option<&str>, setup: Option<&str>) -> moq_auth::Request {
        let mut request = moq_auth::Request::new("relay", moq_auth::Transport::Quic, "/");
        request.query = query.map(str::to_owned);
        request.token = setup.map(|token| moq_auth::Token {
            kind: moq_auth::Token::OUT_OF_BAND,
            value: token.as_bytes().to_vec(),
        });
        request
    }

    /// A ticket's session holds its pull only while its decision reads the ticket's broadcast.
    #[test]
    fn a_ticket_session_reads_the_ticket_only_while_its_grant_does() {
        let recheck = |mount: Option<&str>| Recheck {
            session: SessionRequest::new("/"),
            decided_at: "/live/peer/cam".to_owned(),
            mount: mount.map(str::to_owned),
            start: SystemTime::now(),
            decided: moq_auth::Grant::default(),
        };
        let reads = moq_auth::Grant::new(moq_net::Prefixes::new(), moq_net::Prefixes::all());
        let narrowed = moq_auth::Grant::default();
        let ticket = recheck(Some("live/peer/cam"));
        assert!(ticket.reads_ticket(&reads));
        assert!(
            !ticket.reads_ticket(&narrowed),
            "a narrowed grant reads the ticket"
        );
        assert!(
            !recheck(None).reads_ticket(&reads),
            "a session without a ticket reads one"
        );
    }

    /// A session's start outlives a revoked first credential while an in-band one holds a lease.
    #[test]
    fn a_renewal_keeps_the_sessions_start_after_the_first_credential_goes() {
        let mut starts = Starts::default();
        let first = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let later = first + Duration::from_secs(3600);
        let first_lease = starts.start("s", false, first);
        starts.hold("s".to_owned(), &first_lease);
        let renewal = starts.start("s", true, later);
        assert_eq!(*renewal, first, "a renewal takes the start");
        starts.hold("s".to_owned(), &renewal);
        // The first credential is revoked; the renewal holds on.
        drop(first_lease);
        assert_eq!(*starts.start("s", true, later), first);
        drop(renewal);
        assert_eq!(
            *starts.start("s", true, later),
            later,
            "a session no longer held starts again"
        );
    }

    /// A renewal on a session dialed with `?jwt=` presents the new token alone.
    #[test]
    fn an_attached_admission_presents_its_token_alone() {
        let renewal = request(Some("jwt=first"), Some("second"));
        let attached = session_of(&renewal, true).expect("a session");
        assert_eq!(attached.token(), Some("second"));
        // Without dropping the query, the session presents two tokens.
        let both = session_of(&renewal, false).expect("a session");
        assert!(both.presents_credential() && both.token().is_none());
        session_of(&request(Some("jwt=first"), None), true)
            .expect_err("an attachment without a token");
    }

    /// Returns the access of a private relay that verifies JWTs with `key`, and its key file.
    fn keyed(key: &moq_auth::Key) -> (Access, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("key.jwk");
        key.to_file(&path).expect("writes the key");
        let mut config = crate::Config::default();
        config.auth.key = Some(path);
        let access = Access::load(&config, iroh::SecretKey::generate().public()).expect("private");
        (access, dir)
    }

    /// An unidentified client's chain is refused by name, in its URL and in its SETUP alike.
    #[test]
    fn an_unidentified_client_presenting_a_chain_is_refused() {
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        let (access, _dir) = keyed(&key);
        let chain = "rcan2:abc";
        for request in [
            request(Some(&format!("jwt={chain}")), None),
            request(None, Some(chain)),
        ] {
            let session = session_of(&request, false).expect("a session");
            let rejection = access
                .decide_unidentified(&session, "/", Event::Connect)
                .expect_err("a chain");
            assert!(rejection.reason().contains("key-bound"), "{rejection}");
        }
    }

    /// A token that grants publishing only where an unidentified client may not is refused with a reason that names the rule.
    #[test]
    fn a_grant_the_own_paths_rule_empties_is_refused_by_name() {
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        let (access, _dir) = keyed(&key);
        let mut claims = moq_auth::Claims::default()
            .with_publish(["live".parse::<moq_auth::Prefix>().expect("a prefix")]);
        claims.expires = Some(
            (SystemTime::now() + Duration::from_secs(3600))
                .try_into()
                .expect("after 1970"),
        );
        let token = key.sign(&claims).expect("signed");
        let session =
            session_of(&request(Some(&format!("jwt={token}")), None), false).expect("a session");
        let rejection = access
            .decide_unidentified(&session, "/", Event::Connect)
            .expect_err("nothing left to grant");
        assert!(rejection.reason().contains("own paths"), "{rejection}");
    }

    /// `?token=` is a credential for an unidentified client as for an identified one: verified, never ignored.
    #[test]
    fn a_token_query_is_a_credential() {
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        let (access, _dir) = keyed(&key);
        let mut claims = moq_auth::Claims::default()
            .with_subscribe(["".parse::<moq_auth::Prefix>().expect("a prefix")]);
        claims.expires = Some(
            (SystemTime::now() + Duration::from_secs(3600))
                .try_into()
                .expect("after 1970"),
        );
        let token = key.sign(&claims).expect("signed");
        for query in [format!("token={token}"), format!("jwt={token}")] {
            let session = session_of(&request(Some(&query), None), false).expect("a session");
            let grant = access
                .decide_unidentified(&session, "/", Event::Connect)
                .expect("the token verifies");
            assert!(grant.subscribe.path.matches("live/someone/cam"));
        }
        let forged = session_of(&request(Some("token=a.b.c"), None), false).expect("a session");
        access
            .decide_unidentified(&forged, "/", Event::Connect)
            .expect_err("a token that does not verify");
    }
    /// A token on a WebSocket session from another machine crossed the network in clear, so it is refused unless `--websocket on` takes it.
    #[test]
    fn a_websocket_token_from_another_machine_is_refused() {
        let session = |transport, remote: &str| {
            let mut request = moq_auth::Request::new("relay", transport, "/demo");
            request.remote = Some(remote.parse().expect("an address"));
            request
        };
        let ws = moq_auth::Transport::WebSocket;
        let quic = moq_auth::Transport::Quic;
        for remote in ["127.0.0.1:5000", "[::1]:5000", "[::ffff:127.0.0.1]:5000"] {
            check_cleartext_token(&session(ws, remote), false).expect(remote);
        }
        for remote in [
            "192.168.1.10:5000",
            "[fd00::1]:5000",
            "[::ffff:192.168.1.10]:5000",
        ] {
            let err = check_cleartext_token(&session(ws, remote), false).expect_err(remote);
            assert!(err.contains("in clear"), "{err}");
            check_cleartext_token(&session(ws, remote), true).expect("--websocket on");
            check_cleartext_token(&session(quic, remote), false).expect("WebTransport");
        }
        let mut unknown = session(ws, "127.0.0.1:5000");
        unknown.remote = None;
        check_cleartext_token(&unknown, false).expect_err("no peer address");
    }
}
