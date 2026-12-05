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
    BroadcastTicket, Grant, SessionRequest,
    policy::{self, DynPolicy, Event, PeerRequest, Rejection},
};
use moq_ext_access::policy::Chain;
use moq_net::{Prefix, Prefixes};
use n0_future::task::AbortOnDropHandle;
use tracing::warn;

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
}

impl Anonymous {
    /// Returns the rule of an open relay, or of a private one with the `public` area.
    pub(crate) fn new(open: bool, public: Grant, own_paths: bool) -> Self {
        Self {
            open,
            public,
            own_paths,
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
        let own = peer.map(paths::own_paths).unwrap_or_default();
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
        grant.publish.path = paths::own_publish(&grant.publish.path, &root, None);
        if granted && grant.publish.path.is_empty() && grant.subscribe.path.is_empty() {
            // Named here, rather than refused by moq-relay as a useless grant.
            return Err(Rejection::new(format!(
                "the token grants publishing only under {}, where only identified (iroh) \
                 clients publish, at their own paths, and nothing else",
                paths::owned_roots("or"),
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
    /// As [`start_pull`](Self::start_pull), and the pull is then held
    /// alongside the session, so a session that names an unreachable ticket
    /// still starts. Dropping the returned pull releases the session's hold.
    ///
    /// # Errors
    ///
    /// As [`start_pull`](Self::start_pull).
    pub(crate) async fn pull_ticket(
        &self,
        pulls: &Pulls,
        client: Client,
        name: String,
        ticket: &BroadcastTicket,
        reads_ticket: bool,
        request: Option<&PeerRequest>,
    ) -> Result<Option<HeldPull>, Error> {
        let started = self
            .start_pull(pulls, client, &name, ticket, reads_ticket, request)
            .await?;
        Ok(started.map(|(pull, expires)| HeldPull {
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

#[cfg(test)]
mod tests {
    use iroh_live_node::policy::Policy;

    use super::*;

    /// The open rule for an identified client is what [`relay_policy`](crate::relay_policy) grants, and an unidentified client publishes under `anon/`.
    #[test]
    fn the_open_rule_is_one_for_both_kinds() {
        let open = Anonymous::new(true, Grant::nothing(), false);
        let peer = iroh::SecretKey::generate().public();
        let request = PeerRequest::new(peer, SessionRequest::default(), Event::Connect);
        let relay = n0_future::future::block_on(Policy::decide(&crate::relay_policy(), &request))
            .expect("admitted")
            .grant;
        assert_eq!(open.grant(Some(peer)), Some(relay));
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
        let area = Anonymous::new(false, public.clone(), true);
        let peer = iroh::SecretKey::generate().public();
        assert_eq!(area.grant(None), Some(public));
        let identified = area.grant(Some(peer)).expect("admitted");
        assert!(identified.allows_publish(&format!("live/{peer}/cam")));
        let own_only = Anonymous::new(false, Grant::nothing(), true);
        assert_eq!(
            own_only.grant(None),
            None,
            "no rule for an unidentified client"
        );
        assert!(own_only.grant(Some(peer)).is_some());
    }
}
