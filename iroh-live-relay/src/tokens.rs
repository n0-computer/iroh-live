//! The relay's token verifier for iroh clients: JWTs and rcan capability chains.

use std::{
    collections::VecDeque,
    fmt,
    str::FromStr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use iroh::{EndpointId, PublicKey};
use moq_ext_access::policy::{
    Authorization, Chain, Decision, PeerRequest, Purpose, RcanVerifier, Rejection, Revocations,
    TokenVerifier, parse_principal,
};
use moq_net::Prefix;
use n0_error::e;

use crate::{Config, Error, OwnPaths, iroh_sessions::own_paths, watched::KeyFile};

/// A key whose rcan capability chains the relay accepts, and the root that limits them.
///
/// The flag form is `KEY[@ROOT]`, as `--rcan-principal` takes it. A root
/// limits a chain's grant to the paths at or below it.
///
/// # Examples
///
/// ```
/// use iroh_live_relay::RcanPrincipal;
///
/// let team = iroh::SecretKey::generate().public();
/// let whole_relay = RcanPrincipal::new(team);
/// let one_space = RcanPrincipal::new(team).with_root("spaces/team".parse()?);
/// let parsed: RcanPrincipal = format!("{team}@spaces/team").parse()?;
/// assert_eq!(parsed, one_space);
/// assert_eq!(whole_relay.to_string(), team.to_string());
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct RcanPrincipal {
    key: PublicKey,
    root: Prefix,
}

impl RcanPrincipal {
    /// Creates a principal whose chains may grant anything on the relay.
    #[must_use]
    pub fn new(key: PublicKey) -> Self {
        Self {
            key,
            root: Prefix::all(),
        }
    }

    /// Returns this principal with its chains' grants limited to the paths at or below `root`.
    #[must_use]
    pub fn with_root(mut self, root: Prefix) -> Self {
        self.root = root;
        self
    }

    /// Returns the principal's public key.
    #[must_use]
    pub fn key(&self) -> PublicKey {
        self.key
    }

    /// Returns the root that limits the principal's chains, empty for the whole relay.
    #[must_use]
    pub fn root(&self) -> &Prefix {
        &self.root
    }
}

impl fmt::Display for RcanPrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.root.is_empty() {
            write!(f, "{}", self.key)
        } else {
            write!(f, "{}@{}", self.key, self.root)
        }
    }
}

impl FromStr for RcanPrincipal {
    type Err = Error;

    /// Parses `KEY[@ROOT]`, as [`parse_principal`] does.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (key, root) = parse_principal::<PublicKey>(value).map_err(|err| {
            e!(Error::AccessConfig {
                // Reads "--rcan-principal `KEY`: why".
                message: format!("--rcan-{err}"),
            })
        })?;
        Ok(Self::new(key).with_root(root))
    }
}

impl TryFrom<String> for RcanPrincipal {
    type Error = Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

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
    /// Which tokens also let the client publish at its own paths, as `--auth-own-paths` says.
    own_paths: OwnPaths,
    principals: Vec<Principal>,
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

/// One principal's verifier, as [`IrohTokens`] holds it.
#[derive(Debug, Clone)]
struct Principal {
    verifier: RcanVerifier,
    /// Whether a chain it accepts also lets the client publish at its own paths.
    own_paths: bool,
}

impl IrohTokens {
    /// Creates a verifier of JWTs with `keys`, and of chains that the config's principals issued.
    pub(crate) fn new(
        keys: Option<KeyFile>,
        revoked: Option<Arc<dyn Revocations>>,
        config: &Config,
    ) -> Self {
        let own_paths = config.auth.own_paths;
        let principals = config
            .auth
            .rcan
            .principals
            .iter()
            .map(|principal| {
                let mut verifier = RcanVerifier::new(principal.key.as_verifying_key())
                    .with_root(principal.root.clone());
                if let Some(revoked) = &revoked {
                    verifier = verifier.with_revocations(revoked.clone());
                }
                // A chain is bound to its holder's key, so the own paths it
                // adds are the holder's. `everyone` adds them without a
                // token, so to every chain too.
                let own_paths = match own_paths {
                    OwnPaths::None => false,
                    OwnPaths::Tokens => principal.root.is_empty(),
                    OwnPaths::Everyone => true,
                };
                Principal {
                    verifier,
                    own_paths,
                }
            })
            .collect();
        Self {
            keys,
            own_paths,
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

    /// Verifies a JWT with the key file, and reports whether it adds the client's own paths.
    fn verify_jwt(
        &self,
        token: &str,
        request: &PeerRequest<EndpointId>,
    ) -> Result<(Authorization, bool), Rejection> {
        let keys = self
            .keys
            .as_ref()
            .ok_or_else(|| Rejection::new("this relay verifies no JWTs"))?;
        if self.pulls {
            return Err(Rejection::new(
                "a JWT never makes this relay pull; an rcan chain with the use verb does",
            ));
        }
        let (authorization, unbounded) = keys.verify_unbounded(token, request)?;
        let own_paths = match self.own_paths {
            OwnPaths::None => false,
            // A JWT is a bearer token that anyone it is shared with presents,
            // so it adds them only where it already lets its holder publish.
            OwnPaths::Tokens => unbounded && !authorization.grant.publish.is_empty(),
            // `everyone` adds them without a token, so with any token too.
            OwnPaths::Everyone => true,
        };
        Ok((authorization, own_paths))
    }

    /// Verifies a chain with the principal that issued it, and reports whether it adds the client's own paths.
    fn verify_chain(
        &self,
        token: &str,
        request: &PeerRequest<EndpointId>,
    ) -> Result<(Authorization, bool), Rejection> {
        if self.principals.is_empty() {
            return Err(Rejection::new("this relay verifies no rcan chains"));
        }
        // The principal first: decoding verifies every signature, which a
        // chain of a principal the relay does not know must not cost.
        let principal = Chain::principal_of(token)?;
        // Each key is listed once, see `Config::validate`.
        let principal = self
            .principals
            .iter()
            .find(|known| known.verifier.principal() == principal)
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
        let authorization = principal
            .verifier
            .verify_chain(&chain, request.peer(), purpose)?;
        Ok((authorization, principal.own_paths))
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
        let (mut authorization, add_own_paths) = if Chain::is_chain(token) {
            self.verify_chain(token, request)?
        } else {
            self.verify_jwt(token, request)?
        };
        check_token_expiry(authorization.expires, self.max_lifetime).map_err(Rejection::new)?;
        // Own paths are for publishing, which a pull's decision does not grant.
        if add_own_paths && !self.pulls {
            authorization
                .grant
                .publish
                .extend(own_paths(*request.peer()).iter().cloned());
        }
        Ok(authorization)
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;
    use iroh_live_node::SessionRequest;
    use moq_ext_access::policy::{Event, MoqCapability};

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

    /// Parses `prefix`, which must be valid.
    fn prefix(prefix: &str) -> Prefix {
        prefix.parse().expect("a prefix")
    }

    /// Returns a chain from `principal` to `holder` that reads under `root`.
    fn reader_chain(principal: &SecretKey, holder: &SecretKey, root: &str) -> String {
        let capability = MoqCapability::new().with_subscribe(prefix(root));
        Chain::issue(
            principal.as_signing_key(),
            holder.public().as_verifying_key(),
            &capability,
            in_hours(1),
        )
        .to_token()
    }

    /// Returns a config with `principals`, and with `--auth-own-paths tokens` if `own_paths`.
    fn config(principals: &[RcanPrincipal], own_paths: bool) -> Config {
        let mode = if own_paths {
            OwnPaths::Tokens
        } else {
            OwnPaths::None
        };
        config_with(principals, mode)
    }

    /// Returns a config with `principals` and `--auth-own-paths own_paths`.
    fn config_with(principals: &[RcanPrincipal], own_paths: OwnPaths) -> Config {
        let mut config = Config::default();
        config.auth.rcan.principals = principals.to_vec();
        config.auth.own_paths = own_paths;
        config
    }

    fn tokens(principals: &[RcanPrincipal], own_paths: bool) -> IrohTokens {
        IrohTokens::new(None, None, &config(principals, own_paths))
    }

    /// A principal's key and root must parse, and the root must be a literal path.
    #[test]
    fn a_malformed_rcan_principal_is_refused() {
        let team = key(1).public();
        for bad in [
            format!("{team}@spaces/*"),
            format!("{team}@spaces//team"),
            "not-a-key".to_owned(),
            "not-a-key@spaces".to_owned(),
            // An unset variable in `$KEY@$ROOT` must not grant the whole relay.
            format!("{team}@"),
            format!("{team}@/"),
        ] {
            let err = bad.parse::<RcanPrincipal>().expect_err(&bad);
            assert!(matches!(err, Error::AccessConfig { .. }), "{err}");
        }
    }

    #[test]
    fn iroh_tokens_send_each_kind_to_its_verifier() {
        let (team, device) = (key(1), key(2));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
        let chain = reader_chain(&team, &device, "");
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
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
        let rejection = verifier
            .verify(&reader_chain(&stranger, &device, ""), &request(&device))
            .expect_err("a stranger's chain");
        assert!(rejection.reason().contains("issued"), "{rejection}");
    }

    #[test]
    fn own_paths_follow_the_flag_and_the_principals_root() {
        let (team, device) = (key(1), key(2));
        let own = format!("live/{}/cam", device.public());
        let at_root = reader_chain(&team, &device, "");
        let granted = |verifier: &IrohTokens, chain: &str| {
            verifier
                .verify(chain, &request(&device))
                .expect("accepted")
                .grant
        };
        let off = tokens(&[RcanPrincipal::new(team.public())], false);
        assert!(!granted(&off, &at_root).allows_publish(&own));
        let on = tokens(&[RcanPrincipal::new(team.public())], true);
        let grant = granted(&on, &at_root);
        assert!(grant.allows_publish(&own));
        assert!(grant.allows_publish(&format!("rooms/{}/topic/cam", device.public())));
        assert!(!grant.allows_publish(&format!("live/{}/cam", key(9).public())));
        // A principal below the relay root never adds them.
        let space = tokens(
            &[RcanPrincipal::new(team.public())
                .with_root("spaces/team".parse().expect("a prefix"))],
            true,
        );
        let chain = reader_chain(&team, &device, "spaces/team");
        assert!(!granted(&space, &chain).allows_publish(&own));
    }

    /// Every link must expire, and the chain must not outlive `--max-token-lifetime`.
    #[test]
    fn a_chain_must_expire_within_the_lifetime_limit() {
        let (team, device) = (key(1), key(2));
        let principals = [RcanPrincipal::new(team.public())];
        let capability = MoqCapability::new().with_subscribe(Prefix::all());
        let chain_until = |expires: SystemTime| {
            Chain::issue(
                team.as_signing_key(),
                device.public().as_verifying_key(),
                &capability,
                expires,
            )
            .to_token()
        };
        let mut limited = config(&principals, false);
        limited.auth.max_token_lifetime = Duration::from_secs(7 * 24 * 3600);
        let verifier = IrohTokens::new(None, None, &limited);
        verifier
            .verify(&chain_until(in_hours(7 * 24)), &request(&device))
            .expect("exactly the limit");
        let rejection = verifier
            .verify(&chain_until(in_hours(8 * 24)), &request(&device))
            .expect_err("longer than the limit");
        assert!(
            rejection.reason().contains("--max-token-lifetime"),
            "{rejection}"
        );
        // The default of thirty days admits the same chain.
        tokens(&principals, false)
            .verify(&chain_until(in_hours(8 * 24)), &request(&device))
            .expect("within thirty days");
        tokens(&principals, false)
            .verify(&chain_until(in_hours(31 * 24)), &request(&device))
            .expect_err("longer than thirty days");
    }

    /// Every link must expire within the limit, so a long-lived parent cannot hide behind a short-lived child.
    #[test]
    fn every_link_must_expire_within_the_lifetime_limit() {
        let (team, holder, device) = (key(1), key(2), key(3));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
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
        let mut limited = config(&[RcanPrincipal::new(team.public())], false);
        limited.auth.max_token_lifetime = Duration::from_secs(7 * 24 * 3600);
        let reader = MoqCapability::new().with_subscribe(Prefix::all());
        let holder = alice.public().as_verifying_key();
        let long = Chain::issue(team.as_signing_key(), holder, &reader, in_hours(365 * 24));
        let renewed = long
            .delegate(alice.as_signing_key(), holder, None, in_hours(1))
            .expect("alice holds the chain");
        IrohTokens::new(None, None, &limited)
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

    /// Writes a fresh key to a file in `dir`, and returns it with a verifier of `config` that reads it.
    fn jwt_tokens(dir: &std::path::Path, mut config: Config) -> (moq_auth::Key, IrohTokens) {
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        let path = dir.join("keys.jwk");
        key.to_file(&path).expect("writes the key");
        config.auth.key = Some(path.clone());
        let keys = KeyFile::load(&path).expect("keys");
        (key, IrohTokens::new(Some(keys), None, &config))
    }

    /// Returns a JWT signed with `key`, rooted at `root`, that reads everything below it for an hour.
    fn jwt(key: &moq_auth::Key, root: &str) -> String {
        let claims = moq_auth::Claims::default()
            .with_root(root)
            .with_subscribe([Prefix::all()])
            .with_expires(Some(in_hours(1).try_into().expect("after 1970")));
        key.sign(&claims).expect("signed")
    }

    /// Returns a JWT signed with `key`, rooted at `root`, that reads everything below it and publishes under `demo` for an hour.
    fn publisher_jwt(key: &moq_auth::Key, root: &str) -> String {
        let claims = moq_auth::Claims::default()
            .with_root(root)
            .with_subscribe([Prefix::all()])
            .with_publish([prefix("demo")])
            .with_expires(Some(in_hours(1).try_into().expect("after 1970")));
        key.sign(&claims).expect("signed")
    }

    /// `--auth-own-paths tokens` adds the own paths to a publishing JWT rooted at `/`, and not to one rooted below it.
    #[test]
    fn own_paths_reach_only_a_jwt_rooted_at_the_relay_root() {
        let device = key(2);
        let own = format!("live/{}/cam", device.public());
        let dir = tempfile::tempdir().expect("a temp dir");
        let (key, verifier) = jwt_tokens(dir.path(), config(&[], true));
        let request = PeerRequest::new(device.public(), SessionRequest::new("/"), Event::Connect);
        let whole = verifier
            .verify(&publisher_jwt(&key, ""), &request)
            .expect("admitted");
        assert!(whole.grant.allows_publish(&own));
        let below = verifier
            .verify(&publisher_jwt(&key, "spaces/team"), &request)
            .expect("admitted");
        assert!(!below.grant.allows_publish(&own));
    }

    /// A JWT that only reads never publishes under `--auth-own-paths tokens`, as anyone it is shared with presents it.
    #[test]
    fn own_paths_never_reach_a_read_only_jwt() {
        let device = key(2);
        let own = format!("live/{}/cam", device.public());
        let dir = tempfile::tempdir().expect("a temp dir");
        let (key, verifier) = jwt_tokens(dir.path(), config(&[], true));
        let request = PeerRequest::new(device.public(), SessionRequest::new("/"), Event::Connect);
        let viewer = verifier.verify(&jwt(&key, ""), &request).expect("admitted");
        assert!(viewer.grant.allows_subscribe(&own));
        assert!(viewer.grant.publish.is_empty(), "{viewer:?}");
    }

    /// Under `--auth-own-paths everyone`, a token never grants less than no token: a scoped JWT and a rooted chain add the own paths too.
    #[test]
    fn own_paths_reach_every_token_under_everyone() {
        let (team, device) = (key(1), key(2));
        let own = format!("live/{}/cam", device.public());
        let request = PeerRequest::new(device.public(), SessionRequest::new("/"), Event::Connect);
        let space = RcanPrincipal::new(team.public()).with_root(prefix("spaces/team"));
        let dir = tempfile::tempdir().expect("a temp dir");
        let (key, verifier) = jwt_tokens(dir.path(), config_with(&[space], OwnPaths::Everyone));
        for token in [
            jwt(&key, "spaces/team"),
            jwt(&key, ""),
            reader_chain(&team, &device, "spaces/team"),
        ] {
            let admitted = verifier.verify(&token, &request).expect("admitted");
            assert!(admitted.grant.allows_publish(&own), "{admitted:?}");
        }
    }

    /// In a key set that mixes keys with and without a scope, only a token of a key without one adds the own paths.
    #[test]
    fn own_paths_follow_the_key_that_signed_the_jwt() {
        let device = key(2);
        let own = format!("live/{}/cam", device.public());
        let dir = tempfile::tempdir().expect("a temp dir");
        let unscoped = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        let scoped = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None)
            .expect("a key")
            .with_scope(moq_auth::Scope {
                root: String::new(),
                publish: [prefix("demo")].into_iter().collect(),
                subscribe: moq_net::Prefixes::all(),
            })
            .expect("a scope");
        let set = moq_auth::KeySet {
            keys: vec![Arc::new(scoped.clone()), Arc::new(unscoped.clone())],
        };
        let path = dir.path().join("keys.json");
        set.to_file(&path).expect("writes the set");
        let mut config = config(&[], true);
        config.auth.key = Some(path.clone());
        let verifier = IrohTokens::new(Some(KeyFile::load(&path).expect("keys")), None, &config);
        let request = PeerRequest::new(device.public(), SessionRequest::new("/"), Event::Connect);
        let granted = |key: &moq_auth::Key| {
            verifier
                .verify(&publisher_jwt(key, ""), &request)
                .expect("admitted")
                .grant
        };
        assert!(granted(&unscoped).allows_publish(&own));
        let scoped_grant = granted(&scoped);
        assert!(scoped_grant.allows_publish("demo/cam"));
        assert!(!scoped_grant.allows_publish(&own), "{scoped_grant:?}");
    }

    /// A key with a scope never adds the own paths, whatever root its token claims.
    #[test]
    fn own_paths_never_reach_a_jwt_of_a_scoped_key() {
        let device = key(2);
        let own = format!("live/{}/cam", device.public());
        let dir = tempfile::tempdir().expect("a temp dir");
        let scope = moq_auth::Scope {
            root: "spaces/team".to_owned(),
            publish: moq_net::Prefixes::all(),
            subscribe: moq_net::Prefixes::all(),
        };
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None)
            .expect("a key")
            .with_scope(scope)
            .expect("a scope");
        let path = dir.path().join("keys.jwk");
        key.to_file(&path).expect("writes the key");
        let mut config = config(&[], true);
        config.auth.key = Some(path.clone());
        let keys = KeyFile::load(&path).expect("keys");
        let verifier = IrohTokens::new(Some(keys), None, &config);
        let request = PeerRequest::new(device.public(), SessionRequest::new("/"), Event::Connect);
        // The scope's subtree, spelled from the root `/`.
        let claims = moq_auth::Claims::default()
            .with_root("")
            .with_subscribe(["spaces/team".parse::<Prefix>().expect("a prefix")])
            .with_expires(Some(in_hours(1).try_into().expect("after 1970")));
        let token = key.sign(&claims).expect("within the scope");
        let admitted = verifier.verify(&token, &request).expect("admitted");
        assert!(admitted.grant.allows_subscribe("spaces/team/talk"));
        assert!(!admitted.grant.allows_publish(&own), "{admitted:?}");
    }

    /// A chain whose last link names another key is refused, even when the client signed that link.
    ///
    /// A link to the relay would make the relay a holder of the chain at
    /// every other verifier of the same principal.
    #[test]
    fn a_chain_that_ends_at_another_key_is_refused() {
        let (team, alice) = (key(1), key(2));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
        let gate_to = |audience: &SecretKey| {
            Chain::issue(
                team.as_signing_key(),
                alice.public().as_verifying_key(),
                &MoqCapability::new().with_subscribe(Prefix::all()),
                in_hours(1),
            )
            .delegate(
                alice.as_signing_key(),
                audience.public().as_verifying_key(),
                None,
                SystemTime::now() + Duration::from_secs(60),
            )
            .expect("alice holds the chain")
            .to_token()
        };
        for audience in [key(7), key(8)] {
            let rejection = verifier
                .verify(&gate_to(&audience), &request(&alice))
                .expect_err("addressed to another key");
            assert!(
                rejection.reason().contains("bound to another key"),
                "{rejection}"
            );
        }
    }

    /// A chain of an unknown principal is refused before its signatures are checked, and a known one decodes once.
    #[test]
    fn a_chain_is_matched_to_a_principal_first_and_decoded_once() {
        let (team, stranger, device) = (key(1), key(3), key(2));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
        // A stranger's chain with a broken signature names the principal
        // that issued it, which is all the relay reads of it.
        let mut bytes = reader_chain(&stranger, &device, "")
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

        let chain = reader_chain(&team, &device, "");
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
