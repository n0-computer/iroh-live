//! The admission rules both kinds of client share, apart from their transports.
//!
//! An identified client, an iroh node, is decided by the iroh policy, and an
//! unidentified one by [`Access::decide_unidentified`]. The rules they share
//! live here, once:
//!
//! - A session without a credential gets [`Anonymous`]: the open rule, or
//!   the public area.
//! - A session reads its credential from a [`SessionRequest`], so a token in
//!   the query (`?jwt=` or `?token=`) or in the SETUP counts alike, and two
//!   different tokens, a token of another kind and one that is not UTF-8 are
//!   refused, never taken for no credential.
//! - A bearer token (JWT) is verified with the key file, which refuses new
//!   sessions with a retryable code while it is unusable, and keeps live
//!   ones on the keys last read. A key-bound token (rcan chain) needs an
//!   identified client.
//! - A token valid for longer than `--max-token-lifetime` is refused, and a
//!   session that presents a credential ends at `--max-session`.
//! - Publishing under the owned roots is cut to the client's own paths.
//! - A session that names a ticket holds its pull through
//!   [`Access::pull_ticket`].
//!
//! The adapters, [`IrohSessions`](crate::iroh_sessions::IrohSessions) and
//! the moq-relay admissions in [`unidentified`](crate::unidentified), only
//! read the credential from their transport and control the session. They
//! differ in what a changed decision does to a live session: an identified
//! client gets a GOAWAY, since the relay scopes its origins itself, and an
//! unidentified client's lease is updated in place, which moq-relay
//! applies to the live session.

use std::time::SystemTime;

use iroh::EndpointId;
use iroh_live_node::{
    BroadcastTicket, DECIDE_TIMEOUT, Grant, PathOwnership, SessionRequest,
    policy::{self, DynPolicy, Event, PeerRequest, Rejection},
};
use moq_ext_access::policy::{Chain, decide_within};
use moq_net::{Prefix, Prefixes};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::{
    Access, AccessMode, Error, paths,
    pull::{self, Client, Pulls},
    tokens::check_token_expiry,
};

/// The prefix an unidentified client publishes under on an open relay, as moq-relay's anonymous rules name it.
pub(crate) const ANON: &str = "anon";

/// Why a session without a credential is refused when the relay has no rule for it.
const NO_TOKEN: &str = "this relay admits only token holders, and the session presented no token";

/// What a session without a credential gets: the open rule, or the public area.
#[derive(Debug, Clone)]
pub(crate) struct Anonymous {
    /// Whether the relay is open.
    open: bool,
    /// The `--auth-public-*` prefixes, rooted at `/`.
    public: Grant,
    /// Whether an identified client also publishes at its own paths, as `--auth-own-paths everyone` makes it.
    own_paths: bool,
    /// The rule that names each client's own paths.
    ownership: paths::Ownership,
}

impl Anonymous {
    /// Returns the rule of an open relay, or of a private one with the `public` area.
    pub(crate) fn new(
        open: bool,
        public: Grant,
        own_paths: bool,
        ownership: paths::Ownership,
    ) -> Self {
        Self {
            open,
            public,
            own_paths,
            ownership,
        }
    }

    /// Returns what a session without a credential gets, rooted at `/`, for the client that proved the key `peer`, if any.
    ///
    /// On an open relay every session reads everything, an identified client
    /// publishes at its own paths, and an unidentified one under [`ANON`]. On
    /// a private relay a session gets the public area, and an identified
    /// client also its own paths with `--auth-own-paths everyone`. `None`
    /// refuses the session.
    pub(crate) fn grant(&self, peer: Option<EndpointId>) -> Option<Grant> {
        let own = peer
            .map(|peer| self.ownership.owned_paths(&peer))
            .unwrap_or_default();
        if self.open {
            let publish = match peer {
                Some(_) => own,
                None => Prefixes::from(ANON.parse::<Prefix>().expect("a valid prefix")),
            };
            return Some(Grant::publish_under(publish));
        }
        let mut grant = self.public.clone();
        if self.own_paths {
            grant.publish.extend(own.iter().cloned());
        }
        (!grant.subscribe.is_empty() || !grant.publish.is_empty()).then_some(grant)
    }

    /// Returns the iroh policy for identified clients without a credential.
    pub(crate) fn policy(self) -> impl policy::Policy<EndpointId> {
        policy::from_fn(move |request: &PeerRequest| {
            self.grant(Some(*request.peer()))
                .map(Into::into)
                .ok_or_else(|| Rejection::new(NO_TOKEN))
        })
    }
}

/// A ticket's pull that a session holds, and when the decision that allowed it expires.
pub(crate) struct HeldPull {
    /// Holds the pull, and logs a failed dial.
    _task: AbortOnDropHandle<Option<pull::PullGuard>>,
    /// When the decision that allowed the pull expires, `None` for never.
    pub(crate) expires: Option<SystemTime>,
}

impl Access {
    /// Decides an unidentified client's session at `path`, on the credential `session` presents, as `event`.
    ///
    /// Returns the grant relative to `path`, as moq-relay roots it, with
    /// publishing under the owned roots cut away, and the token's expiry. The
    /// adapter bounds the session by `--max-session`.
    ///
    /// # Errors
    ///
    /// Returns the rejection: of a grant that the own-paths rule leaves
    /// empty, of a credential the relay cannot verify, with
    /// [`unavailable`](crate::watched::unavailable)'s code while the key
    /// file is unusable, of a chain, which needs an identified client, and of
    /// a session without a credential the relay has no rule for.
    pub(crate) fn decide_unidentified(
        &self,
        session: &SessionRequest,
        path: &str,
        event: Event,
    ) -> Result<moq_auth::Grant, Rejection> {
        if self.auth_server {
            return Err(Rejection::new(
                "the auth server decides unidentified clients, not the relay",
            ));
        }
        let mut grant = if self.mode() == AccessMode::Private && session.presents_credential() {
            self.verify_bearer(session, path, event)?
        } else {
            let grant = self
                .anonymous
                .grant(None)
                .ok_or_else(|| Rejection::new(NO_TOKEN))?;
            moq_auth::Grant::new(grant.publish.rebase(path), grant.subscribe.rebase(path))
        };
        // An unidentified client has no own paths, so it publishes nothing
        // under the owned roots, whatever its token grants. The grant is
        // rooted where moq-relay roots it: its own root, or the dialed path.
        let root = grant.root.clone().unwrap_or_else(|| path.to_owned());
        let granted = !grant.publish.path.is_empty();
        grant.publish.path =
            paths::own_publish(self.path_ownership(), &grant.publish.path, &root, None);
        if granted && grant.publish.path.is_empty() && grant.subscribe.path.is_empty() {
            // Named here, rather than refused by moq-relay as a useless grant.
            return Err(Rejection::new(format!(
                "the token grants publishing only under {}, where only identified (iroh) \
                 clients publish, at their own paths, and nothing else",
                paths::owned_roots(self.path_ownership(), "or"),
            )));
        }
        Ok(grant)
    }

    /// Verifies the bearer token `session` presents at `path`, as `event`.
    fn verify_bearer(
        &self,
        session: &SessionRequest,
        path: &str,
        event: Event,
    ) -> Result<moq_auth::Grant, Rejection> {
        let token = session.token().ok_or_else(|| {
            Rejection::new(
                "the session presents a credential no verifier reads: of another kind, not \
                 UTF-8, or one of two different tokens",
            )
        })?;
        if Chain::is_chain(token) {
            return Err(Rejection::new(
                "rcan chains are key-bound and need an identified (iroh) client; present a bearer \
                 token (JWT)",
            ));
        }
        let keys = self
            .key_file()
            .ok_or_else(|| Rejection::new("this relay verifies no JWTs"))?;
        let grant = keys
            .verifier(event)?
            .verify_grant(token, path)
            .map_err(|err| Rejection::new(format!("invalid token: {err}")))?;
        check_token_expiry(grant.expires.map(SystemTime::from), self.max_token_lifetime)
            .map_err(Rejection::new)?;
        Ok(grant)
    }

    /// Starts and holds the pull of `ticket` for a session that named it as `name`, if the session may pull.
    ///
    /// A session pulls only if it reads the ticket's path. With
    /// `--open-pulls` that is enough. Without, the relay's pull policy must
    /// also accept `request` at the ticket's path, which takes an rcan chain.
    /// So a session policy that narrows what a chain reads also keeps it
    /// from pulling. A browser has no request to pass, since a JWT never
    /// pulls. Returns `None` for a session that reads the path but may not
    /// pull: it reads what the publisher pushed there. A pull comes with when
    /// the decision that allowed it expires, `None` for never, which the
    /// session must not outlive.
    ///
    /// The pull is held alongside the session, so a session that names an
    /// unreachable ticket still starts. Dropping the returned pull releases
    /// the session's hold.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::PullDenied`] for a session that may not read the
    /// path, and as [`Pulls::start`] does.
    pub(crate) async fn pull_ticket(
        &self,
        pulls: &Pulls,
        client: Client,
        name: String,
        ticket: &BroadcastTicket,
        reads_ticket: bool,
        request: Option<&PeerRequest>,
    ) -> Result<Option<HeldPull>, Error> {
        if !reads_ticket {
            return Err(e!(Error::PullDenied {
                path: ticket.path().clone()
            }));
        }
        let may_pull = if self.open_pulls {
            Some(None)
        } else if let (Some(policy), Some(request)) = (&self.pull_tokens, request) {
            decide_within(&**policy, request, DECIDE_TIMEOUT)
                .await
                .ok()
                .filter(|auth| auth.grant.allows_subscribe(ticket.path().as_str()))
                .map(|auth| auth.expires)
        } else {
            None
        };
        let Some(expires) = may_pull else {
            debug!(path = %ticket.path(), "serving the ticket's path without a pull");
            return Ok(None);
        };
        let pull = pulls.start(client, &name, ticket)?;
        Ok(Some(HeldPull {
            _task: AbortOnDropHandle::new(tokio::spawn(async move {
                match pull.connected().await {
                    Ok(()) => Some(pull),
                    Err(err) => {
                        warn!(%name, error = format_args!("{err:#}"), "pull failed for the ticket in the URL");
                        None
                    }
                }
            })),
            expires,
        }))
    }
}

/// Returns the policy that decides identified clients' sessions by `anonymous` without a credential, and by `tokens` with one.
pub(crate) fn identified_policy(
    anonymous: Anonymous,
    tokens: Option<impl moq_ext_access::policy::TokenVerifier<EndpointId> + 'static>,
) -> std::sync::Arc<dyn DynPolicy<EndpointId>> {
    let anonymous = anonymous.policy();
    match tokens {
        Some(tokens) => std::sync::Arc::new(
            moq_ext_access::policy::Verify::new(tokens).with_fallback(anonymous),
        ),
        None => std::sync::Arc::new(anonymous),
    }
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
/// Fails with [`Error::NotOwner`] for a ticket whose peer does not own its
/// path. The relay serves a ticket's path whether it
/// pulls or the publisher pushed there, and a viewer takes what it reads as
/// the ticket peer's, so a ticket that names someone else's path would let
/// one peer's broadcast pass for another's.
pub(crate) fn requested_ticket(
    path: &str,
    ownership: &dyn PathOwnership<EndpointId>,
) -> Result<Option<(String, BroadcastTicket)>, Error> {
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
    if !paths::owns(ownership, &ticket) {
        return Err(e!(Error::NotOwner {
            path: ticket.path().clone(),
            peer: ticket.peer(),
        }));
    }
    Ok(Some((name, ticket)))
}

#[cfg(test)]
mod tests {
    use iroh_live_node::{LivePaths, PathConvention, policy::Policy};

    use super::*;

    /// Returns the grant on an open relay for an unidentified client that dialed `path`.
    fn unidentified_open_grant(path: &str) -> Result<moq_auth::Grant, policy::Rejection> {
        let mut config = crate::Config::default();
        config.auth.open = true;
        let access = Access::load(&config, iroh::SecretKey::generate().public()).expect("open");
        access.decide_unidentified(&SessionRequest::new(path), path, Event::Connect)
    }

    /// The open rule for an identified client is what `PublishOwnPaths` over the default rule grants, and an unidentified client publishes under `anon/`.
    #[test]
    fn the_open_rule_is_one_for_both_kinds() {
        let open = Anonymous::new(
            true,
            Grant::nothing(),
            false,
            paths::default_path_ownership(),
        );
        let peer = iroh::SecretKey::generate().public();
        let request = PeerRequest::new(peer, SessionRequest::default(), Event::Connect);
        let relay = n0_future::future::block_on(Policy::decide(
            &iroh_live_node::policy::PublishOwnPaths(paths::default_path_ownership()),
            &request,
        ))
        .expect("admitted")
        .grant;
        assert_eq!(open.grant(Some(peer)), Some(relay.clone()));
        assert!(
            !relay.allows_publish(&format!("rooms/{peer}/topic/cam")),
            "rooms are reserved"
        );
        let unidentified = open.grant(None).expect("admitted");
        assert!(unidentified.allows_publish("anon/cam"));
        assert!(!unidentified.allows_publish(&format!("live/{peer}/cam")));
        assert!(unidentified.allows_subscribe("live/someone/cam"));
    }

    /// On a private relay both kinds get the public area, and only an identified client its own paths too.
    #[test]
    fn the_public_area_is_one_for_both_kinds() {
        let demo: Prefix = "demo".parse().expect("a prefix");
        let public = Grant {
            subscribe: demo.clone().into(),
            publish: demo.into(),
        };
        let area = Anonymous::new(false, public.clone(), true, paths::default_path_ownership());
        let peer = iroh::SecretKey::generate().public();
        assert_eq!(area.grant(None), Some(public));
        let identified = area.grant(Some(peer)).expect("admitted");
        assert!(identified.allows_publish(&format!("live/{peer}/cam")));
        let own_only = Anonymous::new(
            false,
            Grant::nothing(),
            true,
            paths::default_path_ownership(),
        );
        assert_eq!(
            own_only.grant(None),
            None,
            "no rule for an unidentified client"
        );
        assert!(own_only.grant(Some(peer)).is_some());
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
    fn an_open_grant_for_an_unidentified_client_is_reduced_to_the_dialed_path() {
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
        let path = LivePaths::default().path_for(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, path);
        let grant = unidentified_open_grant(&format!("/{ticket}")).expect("a grant");
        assert!(grant.publish.path.is_empty());
        assert!(grant.subscribe.path.matches(""));
    }

    /// A browser cannot publish at the name a pull is read under.
    ///
    /// Pulls are read at the ticket's spelling, which always has a `/` between
    /// the endpoint id and the name.
    #[test]
    fn a_browser_cannot_publish_at_a_pulled_name() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let path = LivePaths::default().path_for(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, path);
        let full = ticket.to_string();
        let bare = full.strip_prefix("ilv1:").expect("a ticket prefix");
        assert!(!a_browser_may_publish(&full));
        assert!(!a_browser_may_publish(bare));
    }

    /// A ticket whose peer does not own its path is refused, whatever it is pushed or pulled.
    #[test]
    fn a_requested_ticket_must_name_its_paths_owner() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let mallory = iroh::SecretKey::from_bytes(&[8; 32]).public();
        let own = LivePaths::default().path_for(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, own.clone());
        let (_, found) = requested_ticket(&format!("/{ticket}"), &*paths::default_path_ownership())
            .expect("an owned ticket")
            .expect("a ticket");
        assert_eq!(found.peer(), peer);

        let forged = BroadcastTicket::at(mallory, own);
        let err = requested_ticket(&format!("/{forged}"), &*paths::default_path_ownership())
            .expect_err("a forged owner");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
        let custom =
            BroadcastTicket::at(peer, moq_net::Path::new("fleet/kiosk/cam").expect("a path"));
        let err = requested_ticket(&format!("/{custom}"), &*paths::default_path_ownership())
            .expect_err("no verifiable owner");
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
