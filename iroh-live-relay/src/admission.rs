//! The admission rules shared by identified and unidentified clients.
//!
//! - A session without a credential gets [`Anonymous`]: the open rule, or
//!   the public area.
//! - The credential comes from a [`SessionRequest`], so `?jwt=`, `?token=`
//!   and the SETUP count alike; two different tokens, a token of another
//!   kind, or a non-UTF-8 one are refused, never taken for no credential.
//! - A bearer token (JWT) is verified with the key file; while that file is
//!   unusable new sessions get a retryable refusal and live ones keep the
//!   keys last read. A key-bound token (rcan chain) needs an identified
//!   client.
//! - A token valid for longer than `--max-token-lifetime` is refused, and a
//!   session with a credential ends at `--max-session`.
//! - Inside a peer area a client publishes only at its spot, and a grant
//!   that publishes above one is refused, never cut.
//! - A session that names a ticket holds its pull through
//!   [`Access::pull_ticket`].
//!
//! The transport adapters, [`IrohSessions`](crate::iroh_sessions::IrohSessions)
//! and [`unidentified`](crate::unidentified), read the credential and act on
//! changed decisions: an identified client gets a GOAWAY, an unidentified
//! client's lease is updated in place.

use std::{sync::atomic::Ordering, time::SystemTime};

use iroh::EndpointId;
use iroh_live_node::{
    BroadcastTicket, DECIDE_TIMEOUT, Grant, PeerAreas, SessionRequest,
    policy::{self, DynPolicy, Event, PeerRequest, Rejection},
};
use moq_ext_access::policy::{Chain, decide_within};
use moq_net::{Prefix, Prefixes};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::{
    Access, AccessMode, Error,
    pull::{self, Client, Pulls},
    tokens::check_token_expiry,
};

/// The prefix an unidentified client publishes under on an open relay.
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
    /// Whether an identified client also publishes at its spots (`--auth-own-paths everyone`).
    own_paths: bool,
    /// The relay's peer areas, which place each client's spots.
    areas: PeerAreas,
}

impl Anonymous {
    /// Returns the rule of an open relay, or of a private one with the `public` area.
    pub(crate) fn new(open: bool, public: Grant, own_paths: bool, areas: PeerAreas) -> Self {
        Self {
            open,
            public,
            own_paths,
            areas,
        }
    }

    /// Returns the grant, rooted at `/`, for a session without a credential from `peer`, if identified.
    ///
    /// On an open relay every session reads everything, an identified client
    /// publishes at its spots and an unidentified one under [`ANON`]. On a
    /// private relay a session gets the public area, plus its spots for an
    /// identified client with `--auth-own-paths everyone`. `None` refuses the
    /// session.
    ///
    /// The spots here are those in the peer areas without groups, such as
    /// `live/<id>`, which leave out every room: a client publishes in a room
    /// only with a token that names it.
    // TODO(upstream): moq-relay checks an announcement only against the
    // grant's prefixes, and no prefix set covers a client's path in every
    // room. If moq-relay could check an announcement by its owner, an open
    // relay and `--auth-own-paths everyone` could give each client its own
    // path in every room too.
    pub(crate) fn grant(&self, peer: Option<EndpointId>) -> Option<Grant> {
        let own = peer
            .map(|peer| self.areas.ungrouped_spots(&peer))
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
    /// Returns `publish`, a grant relative to `root`, cut to `peer`'s spots in the relay's peer areas.
    ///
    /// `root` is `""` for an absolute grant, and a prefix that makes no valid
    /// path under it is dropped. `None` stands for an unidentified client,
    /// which has no spot.
    ///
    /// Pass the grant as the policy decided it, never one rooted elsewhere: a
    /// token for every path, read relative to `/rooms/abc`, grants
    /// `rooms/abc` there although it names no room, so a cut of that grant
    /// would let the client publish in any room it dials.
    ///
    /// # Errors
    ///
    /// Rejects a grant that publishes above a peer area, which is never cut.
    pub(crate) fn cut_publish(
        &self,
        peer: Option<&EndpointId>,
        publish: &Prefixes,
        root: &str,
    ) -> Result<Prefixes, Rejection> {
        let absolute: Prefixes = publish
            .iter()
            .filter_map(|prefix| prefix.rooted(root).ok())
            .collect();
        match self.areas().cut_publish(peer, &absolute) {
            Ok(cut) => Ok(cut.rebase(root)),
            Err(err) => {
                let peer = peer.map(|peer| peer.fmt_short().to_string());
                // A client can trigger this by connecting, so it warns once.
                if self.warned_grant_above_area.swap(true, Ordering::Relaxed) {
                    debug!(?peer, %err, "refusing a grant that publishes above a peer area");
                } else {
                    warn!(?peer, %err, "refusing a grant that publishes above a peer area; later refusals log at debug");
                }
                Err(Rejection::new(err.to_string()))
            }
        }
    }

    /// Decides an unidentified client's session at `path`.
    ///
    /// Returns the grant relative to `path`, with publishing in peer areas
    /// removed, and the token's expiry. The caller applies `--max-session`.
    ///
    /// # Errors
    ///
    /// Rejects a credential the relay cannot verify (retryably while the key
    /// file is unusable), an rcan chain, a grant that publishes above a peer
    /// area, one that publishes only in peer areas and reads nothing, and a
    /// session without a credential the relay has no rule for.
    pub(crate) fn decide_unidentified(
        &self,
        session: &SessionRequest,
        path: &str,
        event: Event,
    ) -> Result<moq_auth::Grant, Rejection> {
        let mut grant = if self.mode() == AccessMode::Private && session.presents_credential() {
            self.verify_bearer(session, path, event)?
        } else {
            let grant = self
                .anonymous
                .grant(None)
                .ok_or_else(|| Rejection::new(NO_TOKEN))?;
            moq_auth::Grant::new(grant.publish.rebase(path), grant.subscribe.rebase(path))
        };
        // moq-relay roots the grant at its own root or the dialed path, and
        // whether it lies above a peer area depends on that root.
        let root = grant.root.clone().unwrap_or_else(|| path.to_owned());
        let granted = !grant.publish.path.is_empty();
        grant.publish.path = self.cut_publish(None, &grant.publish.path, &root)?;
        if granted && grant.publish.path.is_empty() && grant.subscribe.path.is_empty() {
            // A clearer reason than moq-relay's refusal of an empty grant.
            return Err(Rejection::new(
                "the token grants publishing only in peer areas, where only identified (iroh) \
                 clients publish, at their spots, and nothing else",
            ));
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
            .verify_grant_relative_to(token, path)
            .map_err(|err| Rejection::new(format!("invalid token: {err}")))?;
        check_token_expiry(grant.expires.map(SystemTime::from), self.max_token_lifetime)
            .map_err(Rejection::new)?;
        Ok(grant)
    }

    /// Starts and holds the pull of `ticket`, named `name`, if the session may pull.
    ///
    /// The session must read the ticket's path. Unless `--auth-open-pulls` is set,
    /// the pull policy must also accept `request`, which takes an rcan chain;
    /// browsers pass `None` since a JWT never pulls. Returns `None` when the
    /// session may read but not pull. The session must not outlive the
    /// returned [`HeldPull::expires`].
    ///
    /// The dial runs in the background, so an unreachable ticket does not
    /// block the session. Dropping the result releases the hold.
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
                .filter(|auth| auth.allows_subscribe(ticket.path().as_str()))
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

/// Returns the identified-client policy: `tokens` for a credential, `anonymous` otherwise.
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
/// The raw path is parsed first, since decoding a ticket's own escapes would
/// change what it names.
///
/// # Errors
///
/// Fails with [`Error::NotOwner`] for a ticket whose path lies outside its
/// peer's spots in the peer areas without groups of `areas`, see
/// [`PeerAreas::owns_ungrouped_spot`]. Pulling it would let one peer's
/// broadcast pass for another's.
pub(crate) fn requested_ticket(
    path: &str,
    areas: &PeerAreas,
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
    if !areas.owns_ungrouped_spot(&ticket.publisher(), ticket.path().as_str()) {
        return Err(e!(Error::NotOwner {
            path: ticket.path().clone(),
            peer: ticket.publisher(),
        }));
    }
    Ok(Some((name, ticket)))
}

#[cfg(test)]
mod tests {
    use iroh_live_node::PeerArea;

    use super::*;

    /// Returns the relay's default peer areas.
    fn areas() -> PeerAreas {
        crate::AuthConfig::default()
            .peer_areas()
            .expect("the defaults")
    }

    /// Returns the grant on an open relay for an unidentified client that dialed `path`.
    fn unidentified_open_grant(path: &str) -> Result<moq_auth::Grant, policy::Rejection> {
        let mut config = crate::Config::default();
        config.auth.open = true;
        let access = Access::load(&config, iroh::SecretKey::generate().public()).expect("open");
        access.decide_unidentified(&SessionRequest::new(path), path, Event::Connect)
    }

    /// The open mode reads everything and publishes at spots, or under `anon/` for unidentified clients.
    #[test]
    fn the_open_rule_is_one_for_both_kinds() {
        let open = Anonymous::new(true, Grant::nothing(), false, areas());
        let peer = iroh::SecretKey::generate().public();
        let relay = Grant::publish_under(areas().ungrouped_spots(&peer));
        assert_eq!(open.grant(Some(peer)), Some(relay.clone()));
        assert!(
            !relay.allows_publish(&format!("rooms/abc/{peer}/cam")),
            "an open relay grants nothing under a room root"
        );
        let unidentified = open.grant(None).expect("admitted");
        assert!(unidentified.allows_publish("anon/cam"));
        assert!(!unidentified.allows_publish(&format!("live/{peer}/cam")));
        assert!(unidentified.allows_subscribe("live/someone/cam"));
    }

    /// On a private relay both kinds get the public area, and identified clients their spots.
    #[test]
    fn the_public_area_is_one_for_both_kinds() {
        let demo: Prefix = "demo".parse().expect("a prefix");
        let public = Grant {
            subscribe: demo.clone().into(),
            publish: demo.into(),
            expires: None,
        };
        let area = Anonymous::new(false, public.clone(), true, areas());
        let peer = iroh::SecretKey::generate().public();
        assert_eq!(area.grant(None), Some(public));
        let identified = area.grant(Some(peer)).expect("admitted");
        assert!(identified.allows_publish(&format!("live/{peer}/cam")));
        let own_only = Anonymous::new(false, Grant::nothing(), true, areas());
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
        assert!(!a_browser_may_publish("rooms/abc/someone/cam"));
    }

    /// The grant is rooted at the dialed path, so its publish half must not reach below it.
    #[test]
    fn an_open_grant_for_an_unidentified_client_is_reduced_to_the_dialed_path() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        for dialed in [
            format!("/live/{peer}"),
            format!("/rooms/abc/{peer}"),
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
        let path = PeerArea::default().path_for(peer, "cam").expect("a path");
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
        let path = PeerArea::default().path_for(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, path);
        let full = ticket.to_string();
        let bare = full.strip_prefix("ilv1:").expect("a ticket prefix");
        assert!(!a_browser_may_publish(&full));
        assert!(!a_browser_may_publish(bare));
    }

    /// A ticket whose peer does not own its path is refused.
    #[test]
    fn a_requested_ticket_must_name_its_paths_owner() {
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let mallory = iroh::SecretKey::from_bytes(&[8; 32]).public();
        let own = PeerArea::default().path_for(peer, "cam").expect("a path");
        let ticket = BroadcastTicket::at(peer, own.clone());
        let (_, found) = requested_ticket(&format!("/{ticket}"), &areas())
            .expect("an owned ticket")
            .expect("a ticket");
        assert_eq!(found.publisher(), peer);

        let forged = BroadcastTicket::at(mallory, own);
        let err = requested_ticket(&format!("/{forged}"), &areas()).expect_err("a forged owner");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
        let custom =
            BroadcastTicket::at(peer, moq_net::Path::new("fleet/kiosk/cam").expect("a path"));
        let err =
            requested_ticket(&format!("/{custom}"), &areas()).expect_err("no verifiable owner");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
        // A room path names its member, but a member never offers it to a pull.
        let room = BroadcastTicket::at(
            peer,
            moq_net::Path::new(&format!("rooms/abc/{peer}/cam")).expect("a path"),
        );
        let err = requested_ticket(&format!("/{room}"), &areas()).expect_err("a room path");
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
