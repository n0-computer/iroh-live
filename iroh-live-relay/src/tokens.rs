//! The relay's token verifier for iroh clients: JWTs and rcan capability chains.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use iroh::EndpointId;
use iroh_live_node::PathOwnership;
use moq_ext_access::policy::{
    Chain, Decision, PeerRequest, Purpose, RcanVerifier, Rejection, TokenVerifier,
};

use crate::{Config, OwnPaths, iroh_sessions::relay_paths, watched::KeyFile};

/// The relay's [`TokenVerifier`] for iroh clients: JWTs with a key file, chains with principals.
///
/// A token that starts with `rcan2:` is a capability chain, which the
/// principal that issued its first link decides. Any other token is a JWT. A
/// token the relay has no verifier for is a rejection, so a client cannot get
/// the anonymous rules by sending one.
///
/// Every token, and every link of a chain, must expire within
/// `--max-token-lifetime`, unless that is `never`.
#[derive(Debug, Clone)]
pub(crate) struct IrohTokens {
    keys: Option<KeyFile>,
    /// Whether a token also lets the client publish at its own paths, as `--auth-own-paths everyone` does.
    own_paths: bool,
    principals: Vec<RcanVerifier>,
    max_lifetime: Duration,
    /// Whether this verifier decides pulls rather than sessions.
    pulls: bool,
    /// The chains decoded last, shared by every clone.
    decoded: Arc<Mutex<Decoded>>,
}

/// How many decoded chains [`Decoded`] keeps.
const DECODED_CHAINS: usize = 64;

/// The chains of the configured principals decoded last, by token.
///
/// Decoding verifies every link's signature, and one session that names a
/// ticket is decided at two paths and for its pull, then again on every key
/// file change. A chain decodes the same whenever it is presented, as its
/// expiry is checked at each decision, so each is decoded once while it is
/// among the last [`DECODED_CHAINS`].
#[derive(Debug, Default)]
struct Decoded(VecDeque<(String, Chain)>);

impl Decoded {
    /// Returns the chain `token` decoded to, if it is among the last decoded.
    fn get(&self, token: &str) -> Option<Chain> {
        self.0
            .iter()
            .find(|(decoded, _)| decoded == token)
            .map(|(_, chain)| chain.clone())
    }

    /// Records that `token` decoded to `chain`, forgetting the oldest beyond the limit.
    fn insert(&mut self, token: &str, chain: Chain) {
        if self.0.len() >= DECODED_CHAINS {
            self.0.pop_front();
        }
        self.0.push_back((token.to_owned(), chain));
    }
}

impl IrohTokens {
    /// Creates a verifier of JWTs with `keys`, and of chains that the config's principals issued.
    pub(crate) fn new(keys: Option<KeyFile>, config: &Config) -> Self {
        let principals = config
            .auth
            .rcan
            .principals
            .iter()
            .map(|principal| RcanVerifier::new(principal.as_verifying_key()))
            .collect();
        Self {
            keys,
            // `everyone` gets them without a token, so with one too.
            own_paths: config.auth.own_paths == OwnPaths::Everyone,
            principals,
            max_lifetime: config.auth.max_token_lifetime,
            pulls: false,
            decoded: Default::default(),
        }
    }

    /// Returns this verifier deciding pulls instead of sessions.
    ///
    /// Its grant's subscribe half holds where a chain grants `read` and
    /// `use`. A JWT never pulls.
    pub(crate) fn for_pulls(&self) -> Self {
        Self {
            pulls: true,
            ..self.clone()
        }
    }

    /// Verifies a JWT with the key file.
    fn verify_jwt(&self, token: &str, request: &PeerRequest<EndpointId>) -> Decision {
        let keys = self
            .keys
            .as_ref()
            .ok_or_else(|| Rejection::new("this relay verifies no JWTs"))?;
        if self.pulls {
            return Err(Rejection::new(
                "a JWT never makes this relay pull; an rcan chain with the use verb does",
            ));
        }
        keys.verify(token, request)
    }

    /// Verifies a chain with the principal that issued it.
    fn verify_chain(&self, token: &str, request: &PeerRequest<EndpointId>) -> Decision {
        if self.principals.is_empty() {
            return Err(Rejection::new("this relay verifies no rcan chains"));
        }
        // The principal first: decoding verifies every signature, which a
        // chain of a principal the relay does not know must not cost.
        let principal = Chain::principal_of(token)?;
        let verifier = self
            .principals
            .iter()
            .find(|verifier| verifier.principal() == principal)
            .ok_or_else(|| Rejection::new("no rcan principal of this relay issued the chain"))?;
        let chain = self.decode(token)?;
        // Each link, not only the earliest: a holder delegates until its own link expires.
        check_lifetime(
            "a link of the chain",
            chain.latest_expiry(),
            self.max_lifetime,
        )
        .map_err(Rejection::new)?;
        let purpose = if self.pulls {
            Purpose::Pull
        } else {
            Purpose::Session
        };
        verifier.verify_chain(&chain, request.peer(), purpose)
    }

    /// Decodes the chain `token`, or returns it as decoded before.
    fn decode(&self, token: &str) -> Result<Chain, Rejection> {
        if let Some(chain) = self.decoded.lock().expect("poisoned").get(token) {
            return Ok(chain);
        }
        let chain: Chain = token.parse()?;
        self.decoded
            .lock()
            .expect("poisoned")
            .insert(token, chain.clone());
        Ok(chain)
    }
}

/// Refuses a token that never expires, or stays valid for longer than `max` from now, as `--max-token-lifetime` does.
pub(crate) fn check_token_expiry(expires: Option<SystemTime>, max: Duration) -> Result<(), String> {
    check_lifetime("the token", expires, max)
}

/// Refuses `what` if it never expires, or stays valid for longer than `max` from now.
///
/// A `max` of [`Duration::MAX`] accepts any expiry. One second of slack keeps
/// a chain signed for exactly `max` valid, since its expiry is one second
/// after the last second its link names.
fn check_lifetime(what: &str, expires: Option<SystemTime>, max: Duration) -> Result<(), String> {
    if max == Duration::MAX {
        return Ok(());
    }
    let Some(expires) = expires else {
        return Err(format!(
            "{what} never expires, which this relay refuses unless --max-token-lifetime is never"
        ));
    };
    let left = expires
        .duration_since(SystemTime::now())
        .unwrap_or_default();
    if left > max.saturating_add(Duration::from_secs(1)) {
        return Err(format!(
            "{what} is valid for another {}, longer than this relay's --max-token-lifetime of {}",
            humantime::format_duration(Duration::from_secs(left.as_secs())),
            humantime::format_duration(max)
        ));
    }
    Ok(())
}

impl TokenVerifier<EndpointId> for IrohTokens {
    fn verify(&self, token: &str, request: &PeerRequest<EndpointId>) -> Decision {
        let mut authorization = if Chain::is_chain(token) {
            self.verify_chain(token, request)?
        } else {
            self.verify_jwt(token, request)?
        };
        check_token_expiry(authorization.expires, self.max_lifetime).map_err(Rejection::new)?;
        // Own paths are for publishing, which a pull's decision does not grant.
        if self.own_paths && !self.pulls {
            authorization
                .grant
                .publish
                .extend(relay_paths().owned_paths(request.peer()));
        }
        Ok(authorization)
    }
}

#[cfg(test)]
mod tests {
    use iroh::{PublicKey, SecretKey};
    use iroh_live_node::SessionRequest;
    use moq_ext_access::policy::{Event, MoqCapability};
    use moq_net::Prefix;

    use super::*;

    fn key(seed: u8) -> SecretKey {
        SecretKey::from_bytes(&[seed; 32])
    }

    fn request(peer: &SecretKey) -> PeerRequest<EndpointId> {
        PeerRequest::new(peer.public(), SessionRequest::default(), Event::Connect)
    }

    fn in_hours(hours: u64) -> SystemTime {
        SystemTime::now() + Duration::from_secs(hours * 3600)
    }

    /// Returns a chain from `principal` to `holder` that reads everything, valid until `expires`.
    fn reader_chain(principal: &SecretKey, holder: &SecretKey, expires: SystemTime) -> String {
        let capability = MoqCapability::new().with_subscribe(Prefix::all());
        Chain::issue(
            principal.as_signing_key(),
            holder.public().as_verifying_key(),
            &capability,
            expires,
        )
        .to_token()
    }

    /// Returns a chain from `principal` to `holder` that reads `prefix`, valid for an hour.
    fn chain_over(principal: &SecretKey, holder: &SecretKey, prefix: &str) -> String {
        let capability =
            MoqCapability::new().with_subscribe(prefix.parse::<Prefix>().expect("a prefix"));
        Chain::issue(
            principal.as_signing_key(),
            holder.public().as_verifying_key(),
            &capability,
            in_hours(1),
        )
        .to_token()
    }

    /// Returns a config with `principals`, and with `--auth-own-paths everyone` if `own_paths`.
    fn config(principals: &[PublicKey], own_paths: bool) -> Config {
        let mut config = Config::default();
        config.auth.rcan.principals = principals.to_vec();
        if own_paths {
            config.auth.own_paths = OwnPaths::Everyone;
        }
        config
    }

    fn tokens(principals: &[PublicKey], own_paths: bool) -> IrohTokens {
        IrohTokens::new(None, &config(principals, own_paths))
    }

    #[test]
    fn iroh_tokens_send_each_kind_to_its_verifier() {
        let (team, device) = (key(1), key(2));
        let verifier = tokens(&[team.public()], false);
        let chain = reader_chain(&team, &device, in_hours(1));
        let grant = verifier
            .verify(&chain, &request(&device))
            .expect("the principal accepts its chain")
            .grant;
        assert!(grant.allows_subscribe("live/someone/cam"));
        let jwt = verifier
            .verify("a.b.c", &request(&device))
            .expect_err("no key file");
        assert!(jwt.reason().contains("no JWTs"), "{jwt}");
        let no_principal = tokens(&[], false);
        let rejection = no_principal
            .verify(&chain, &request(&device))
            .expect_err("no principal");
        assert!(rejection.reason().contains("no rcan chains"), "{rejection}");
    }

    #[test]
    fn a_chain_from_no_principal_is_refused() {
        let (team, stranger, device) = (key(1), key(3), key(2));
        let verifier = tokens(&[team.public()], false);
        let rejection = verifier
            .verify(
                &reader_chain(&stranger, &device, in_hours(1)),
                &request(&device),
            )
            .expect_err("a stranger's chain");
        assert!(rejection.reason().contains("issued"), "{rejection}");
    }

    /// `--auth-own-paths everyone` adds the own paths to a token session too, and to no pull.
    #[test]
    fn own_paths_follow_the_flag() {
        let (team, device) = (key(1), key(2));
        let own = format!("live/{}/cam", device.public());
        let chain = reader_chain(&team, &device, in_hours(1));
        let granted = |verifier: &IrohTokens| {
            verifier
                .verify(&chain, &request(&device))
                .expect("accepted")
                .grant
        };
        assert!(!granted(&tokens(&[team.public()], false)).allows_publish(&own));
        let grant = granted(&tokens(&[team.public()], true));
        assert!(grant.allows_publish(&own));
        assert!(!grant.allows_publish(&format!("rooms/room/{}/cam", device.public())));
        assert!(!grant.allows_publish(&format!("live/{}/cam", key(9).public())));
    }

    /// The own-path flag widens what a token publishes, never what it reads.
    #[test]
    fn a_token_with_own_paths_keeps_its_subscribe_half() {
        let (team, device) = (key(1), key(2));
        let id = device.public();
        let verifier = tokens(&[team.public()], true);
        let grant = verifier
            .verify(&chain_over(&team, &device, "a"), &request(&device))
            .expect("accepted")
            .grant;
        assert!(grant.allows_subscribe("a/cam"));
        let own = format!("live/{id}/cam");
        assert!(grant.allows_publish(&own), "{own}");
        assert!(!grant.allows_subscribe(&own), "{own}");
        assert!(!grant.allows_publish(&format!("rooms/room/{id}/cam")));
        assert!(!grant.allows_subscribe("b/cam"));
        assert!(!grant.allows_subscribe(&format!("live/{}/cam", key(9).public())));
        assert!(!grant.allows_publish("a/cam"), "the chain only reads");
    }

    /// A token holder gets its token's grant, and a peer without one its own paths.
    #[test]
    fn the_open_rules_are_the_fallback_of_a_verifier() {
        let (team, device, anonymous) = (key(1), key(2), key(3));
        let policy = moq_ext_access::policy::Verify::new(tokens(&[team.public()], false))
            .with_fallback(moq_ext_access::policy::PublishOwnPaths(relay_paths()));
        let decide = |request: &PeerRequest<EndpointId>| {
            n0_future::future::block_on(moq_ext_access::policy::Policy::decide(&policy, request))
                .expect("admitted")
                .grant
        };

        let chain = chain_over(&team, &device, "a");
        let with_token = PeerRequest::new(
            device.public(),
            SessionRequest::default().with_token(chain),
            Event::Connect,
        );
        let holder = decide(&with_token);
        assert!(holder.allows_subscribe("a/cam"));
        assert!(!holder.allows_subscribe("b/cam"));
        assert!(!holder.allows_publish(&format!("live/{}/cam", device.public())));

        let peer = anonymous.public();
        let own = decide(&request(&anonymous));
        assert!(own.allows_publish(&format!("live/{peer}/cam")));
        assert!(!own.allows_publish(&format!("rooms/room/{peer}/cam")));
        assert!(!own.allows_publish(&format!("live/{}/cam", device.public())));
        assert!(own.allows_subscribe("b/cam"));
    }

    /// Every link must expire, and the chain must not outlive `--max-token-lifetime`.
    #[test]
    fn a_chain_must_expire_within_the_lifetime_limit() {
        let (team, device) = (key(1), key(2));
        let principals = [team.public()];
        let mut limited = config(&principals, false);
        limited.auth.max_token_lifetime = Duration::from_secs(7 * 24 * 3600);
        let verifier = IrohTokens::new(None, &limited);
        verifier
            .verify(
                &reader_chain(&team, &device, in_hours(7 * 24)),
                &request(&device),
            )
            .expect("exactly the limit");
        let rejection = verifier
            .verify(
                &reader_chain(&team, &device, in_hours(8 * 24)),
                &request(&device),
            )
            .expect_err("longer than the limit");
        assert!(
            rejection.reason().contains("--max-token-lifetime"),
            "{rejection}"
        );
        // The default of thirty days admits the same chain.
        tokens(&principals, false)
            .verify(
                &reader_chain(&team, &device, in_hours(8 * 24)),
                &request(&device),
            )
            .expect("within thirty days");
        tokens(&principals, false)
            .verify(
                &reader_chain(&team, &device, in_hours(31 * 24)),
                &request(&device),
            )
            .expect_err("longer than thirty days");
    }

    /// Every link must expire within the limit, so a long-lived parent cannot hide behind a short-lived child.
    #[test]
    fn every_link_must_expire_within_the_lifetime_limit() {
        let (team, holder, device) = (key(1), key(2), key(3));
        let verifier = tokens(&[team.public()], false);
        let capability = MoqCapability::new().with_subscribe(Prefix::all());
        let parent = Chain::issue(
            team.as_signing_key(),
            holder.public().as_verifying_key(),
            &capability,
            in_hours(60 * 24),
        );
        let child = parent
            .delegate(
                holder.as_signing_key(),
                device.public().as_verifying_key(),
                None,
                in_hours(1),
            )
            .expect("delegated");
        let rejection = verifier
            .verify(&child.to_token(), &request(&device))
            .expect_err("the parent outlives the limit");
        assert!(
            rejection.reason().contains("a link of the chain"),
            "{rejection}"
        );
        // Both links within the limit: the session ends with the earliest.
        let parent = Chain::issue(
            team.as_signing_key(),
            holder.public().as_verifying_key(),
            &capability,
            in_hours(10 * 24),
        );
        let child = parent
            .delegate(
                holder.as_signing_key(),
                device.public().as_verifying_key(),
                None,
                in_hours(1),
            )
            .expect("delegated");
        let authorization = verifier
            .verify(&child.to_token(), &request(&device))
            .expect("within the limit");
        assert_eq!(authorization.expires, child.expires());
        assert!(child.expires() < parent.expires());
    }

    /// A short link at the end does not bring a long link under the limit.
    #[test]
    fn a_short_link_does_not_hide_a_long_one() {
        let (team, alice) = (key(1), key(2));
        let mut limited = config(&[team.public()], false);
        limited.auth.max_token_lifetime = Duration::from_secs(7 * 24 * 3600);
        let reader = MoqCapability::new().with_subscribe(Prefix::all());
        let holder = alice.public().as_verifying_key();
        let long = Chain::issue(team.as_signing_key(), holder, &reader, in_hours(365 * 24));
        let renewed = long
            .delegate(alice.as_signing_key(), holder, None, in_hours(1))
            .expect("alice holds the chain");
        IrohTokens::new(None, &limited)
            .verify(&renewed.to_token(), &request(&alice))
            .expect_err("the first link is valid for longer than the limit");
    }

    /// A lifetime limit of `never` accepts any expiry and none, without overflowing.
    #[test]
    fn a_limit_of_never_accepts_tokens_that_never_expire() {
        check_token_expiry(Some(in_hours(24)), Duration::MAX).expect("within the limit");
        check_token_expiry(None, Duration::MAX).expect("no limit");
        let err = check_token_expiry(None, Duration::from_secs(3600)).expect_err("never expires");
        assert!(err.contains("never"), "{err}");
    }

    /// A chain of an unknown principal is refused before its signatures are checked, and a known one decodes once.
    #[test]
    fn a_chain_is_matched_to_a_principal_first_and_decoded_once() {
        let (team, stranger, device) = (key(1), key(3), key(2));
        let verifier = tokens(&[team.public()], false);
        // A stranger's chain with a broken signature names the principal
        // that issued it, which is all the relay reads of it.
        let mut bytes = reader_chain(&stranger, &device, in_hours(1))
            .parse::<Chain>()
            .expect("a chain")
            .to_bytes();
        *bytes.last_mut().expect("a signature") ^= 1;
        let forged = format!(
            "rcan2:{}",
            data_encoding::BASE32_NOPAD
                .encode(&bytes)
                .to_ascii_lowercase()
        );
        let rejection = verifier
            .verify(&forged, &request(&device))
            .expect_err("a stranger's chain");
        assert!(
            rejection.reason().contains("no rcan principal"),
            "{rejection}"
        );
        assert!(verifier.decoded.lock().expect("poisoned").0.is_empty());

        let chain = reader_chain(&team, &device, in_hours(1));
        let pulls = verifier.for_pulls();
        verifier
            .verify(&chain, &request(&device))
            .expect("a session");
        pulls
            .verify(&chain, &request(&device))
            .expect_err("reads but never pulls");
        verifier
            .verify(&chain, &request(&device))
            .expect("a session again");
        assert_eq!(verifier.decoded.lock().expect("poisoned").0.len(), 1);
    }
}
