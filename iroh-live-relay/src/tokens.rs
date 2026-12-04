//! The relay's token verifier for iroh clients: JWTs and rcan capability chains.

use std::{
    collections::BTreeMap,
    fmt,
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime},
};

use iroh::{EndpointId, PublicKey};
use moq_ext_access::policy::{
    Authorization, Chain, Decision, PeerRequest, RcanVerifier, Rejection, Revocations,
    TokenVerifier,
};
use moq_net::Prefix;
use n0_error::e;
use tracing::debug;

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

    /// Parses `KEY[@ROOT]`, splitting at the first `@`, which a key never holds.
    ///
    /// The root may start and end with `/`.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = |why: String| {
            e!(Error::AccessConfig {
                message: format!("--rcan-principal `{value}`: {why}"),
            })
        };
        let (key, root) = value.split_once('@').unwrap_or((value, ""));
        let key = key
            .parse::<PublicKey>()
            .map_err(|err| invalid(format!("the key is not an endpoint id: {err}")))?;
        let root = match root.trim_matches('/') {
            "" => Prefix::all(),
            root => root
                .parse::<Prefix>()
                .map_err(|err| invalid(format!("the root is not a literal path: {err}")))?,
        };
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
/// A token that starts with `rcan2:` is a capability chain. Its first issuer
/// is read before any signature, so a chain from no principal costs no
/// signature check, and the first principal that accepts it decides. Any
/// other token is a JWT. A token the relay has no verifier for is a
/// rejection, so a client cannot get the anonymous rules by sending one.
///
/// Every token, and every link of a chain, must expire within
/// `--max-token-lifetime`, unless that is `never`. A client may address the
/// last link of its chain to the relay's endpoint id, if it signed that link.
#[derive(Debug, Clone)]
pub(crate) struct IrohTokens {
    keys: Option<KeyFile>,
    /// Whether a JWT rooted at `/` also lets the client publish at its own paths.
    own_paths: bool,
    /// The principals' verifiers, by the principal's key.
    principals: BTreeMap<[u8; 32], Vec<Principal>>,
    max_lifetime: Duration,
    /// Whether this verifier decides pulls rather than sessions.
    pulls: bool,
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
    ///
    /// A chain may end at `relay_id`, the relay's endpoint id.
    pub(crate) fn new(
        keys: Option<KeyFile>,
        revoked: Option<Arc<dyn Revocations>>,
        config: &Config,
        relay_id: EndpointId,
    ) -> Self {
        // `everyone` gets them without a token, so with one too.
        let own_paths = config.auth.own_paths != OwnPaths::None;
        let mut principals: BTreeMap<[u8; 32], Vec<Principal>> = BTreeMap::new();
        for principal in &config.auth.rcan.principals {
            let mut verifier = RcanVerifier::new(principal.key.as_verifying_key())
                .with_root(principal.root.clone())
                .with_service(relay_id.as_verifying_key());
            if let Some(revoked) = &revoked {
                verifier = verifier.with_revocations(revoked.clone());
            }
            principals
                .entry(*principal.key.as_bytes())
                .or_default()
                .push(Principal {
                    verifier,
                    own_paths: own_paths && principal.root.is_empty(),
                });
        }
        Self {
            keys,
            own_paths,
            principals,
            max_lifetime: config.auth.max_token_lifetime,
            pulls: false,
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
            .ok_or_else(|| Rejection::new("this relay verifies no JWTs, only rcan chains"))?;
        if self.pulls {
            return Err(Rejection::new(
                "a JWT never makes this relay pull; an rcan chain with the use verb does",
            ));
        }
        let (authorization, rooted) = keys.verify_rooted(token, request)?;
        Ok((authorization, self.own_paths && rooted))
    }

    /// Verifies a chain with the principals that issued it, and reports whether it adds the client's own paths.
    fn verify_chain(
        &self,
        token: &str,
        request: &PeerRequest<EndpointId>,
    ) -> Result<(Authorization, bool), Rejection> {
        if self.principals.is_empty() {
            return Err(Rejection::new(
                "this relay verifies no rcan chains, only JWTs",
            ));
        }
        let principal = Chain::peek_principal(token)?;
        let candidates = self
            .principals
            .get(principal.as_bytes())
            .ok_or_else(|| Rejection::new("no rcan principal of this relay issued the chain"))?;
        let chain: Chain = token.parse()?;
        if self.max_lifetime != Duration::MAX && !chain.every_link_expires() {
            return Err(Rejection::new(
                "a link of the chain never expires, which this relay refuses unless \
                 --max-token-lifetime is never",
            ));
        }
        let (mut expired, mut last) = (None, None);
        for principal in candidates {
            let verifier = &principal.verifier;
            let decision = if self.pulls {
                verifier.verify_pull(&chain, request.peer())
            } else {
                verifier.verify_chain(&chain, request.peer())
            };
            match decision {
                Ok(authorization) => return Ok((authorization, principal.own_paths)),
                Err(rejection) => {
                    debug!(
                        reason = rejection.reason(),
                        "an rcan principal rejected the chain"
                    );
                    if matches!(rejection.code(), moq_net::Error::Expired) {
                        expired = Some(rejection);
                    } else {
                        last = Some(rejection);
                    }
                }
            }
        }
        Err(expired
            .or(last)
            .unwrap_or_else(|| Rejection::new("no rcan principal accepts the chain")))
    }
}

/// Refuses a token that never expires, or stays valid for longer than `max` from now, as `--max-token-lifetime` does.
///
/// A `max` of [`Duration::MAX`] accepts any token. One second of slack keeps
/// a chain signed for exactly `max` valid, since its expiry is one second
/// after the last second its link names.
pub(crate) fn check_token_expiry(expires: Option<SystemTime>, max: Duration) -> Result<(), String> {
    if max == Duration::MAX {
        return Ok(());
    }
    let Some(expires) = expires else {
        return Err(
            "the token never expires, which this relay refuses unless --max-token-lifetime is never"
                .to_owned(),
        );
    };
    let left = expires
        .duration_since(SystemTime::now())
        .unwrap_or_default();
    if left > max.saturating_add(Duration::from_secs(1)) {
        return Err(format!(
            "the token is valid for another {}, longer than this relay's --max-token-lifetime \
             of {}",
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
    use moq_ext_access::policy::{DEFAULT_MOUNT, Event, MoqCapability};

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
            DEFAULT_MOUNT,
            in_hours(1),
        )
        .to_token()
    }

    /// Returns a config with `principals`, and with `--auth-own-paths tokens` if `own_paths`.
    fn config(principals: &[RcanPrincipal], own_paths: bool) -> Config {
        let mut config = Config::default();
        config.auth.rcan.principals = principals.to_vec();
        if own_paths {
            config.auth.own_paths = OwnPaths::Tokens;
        }
        config
    }

    /// The endpoint id of the relay the verifiers in these tests run on.
    fn relay() -> SecretKey {
        key(7)
    }

    fn tokens(principals: &[RcanPrincipal], own_paths: bool) -> IrohTokens {
        IrohTokens::new(None, None, &config(principals, own_paths), relay().public())
    }

    #[test]
    fn rcan_principals_parse() {
        let team = key(1).public();
        let whole: RcanPrincipal = team.to_string().parse().expect("a key");
        assert_eq!(whole, RcanPrincipal::new(team));
        let space: RcanPrincipal = format!("{team}@spaces/team").parse().expect("a root");
        assert_eq!(space.root().as_str(), "spaces/team");
        assert_eq!(space.to_string(), format!("{team}@spaces/team"));
        assert_eq!(space.to_string().parse::<RcanPrincipal>().unwrap(), space);
        let slashed: RcanPrincipal = format!("{team}@/spaces/team/").parse().expect("slashes");
        assert_eq!(slashed, space);
        for bad in [
            format!("{team}@spaces/*"),
            format!("{team}@**"),
            format!("{team}@spaces//team"),
            format!("{team}@spaces\\"),
            "not-a-key".to_owned(),
            "not-a-key@spaces".to_owned(),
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
        let v1 = verifier
            .verify("rcan1:aaaa", &request(&device))
            .expect_err("version 1");
        assert!(v1.reason().contains("version 1"), "{v1}");
    }

    #[test]
    fn a_chain_from_no_principal_is_refused_before_any_verifier() {
        let (team, stranger, device) = (key(1), key(3), key(2));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
        let rejection = verifier
            .verify(&reader_chain(&stranger, &device, ""), &request(&device))
            .expect_err("a stranger's chain");
        assert!(rejection.reason().contains("issued"), "{rejection}");
    }

    #[test]
    fn the_first_principal_that_accepts_decides() {
        let (team, device) = (key(1), key(2));
        let chain = reader_chain(&team, &device, "spaces/b");
        let a = RcanPrincipal::new(team.public()).with_root("spaces/a".parse().expect("a prefix"));
        let b = RcanPrincipal::new(team.public()).with_root("spaces/b".parse().expect("a prefix"));
        for order in [[a.clone(), b.clone()], [b, a]] {
            let grant = tokens(&order, false)
                .verify(&chain, &request(&device))
                .expect("one root covers the chain")
                .grant;
            assert!(grant.allows_subscribe("spaces/b/cam"));
            assert!(!grant.allows_subscribe("spaces/a/cam"));
        }
    }

    #[test]
    fn a_principals_root_narrows_a_wider_chain_and_refuses_one_outside() {
        let (team, device) = (key(1), key(2));
        let space = tokens(
            &[RcanPrincipal::new(team.public())
                .with_root("spaces/team".parse().expect("a prefix"))],
            false,
        );
        let grant = space
            .verify(&reader_chain(&team, &device, ""), &request(&device))
            .expect("the chain covers the root")
            .grant;
        assert!(grant.allows_subscribe("spaces/team/cam"));
        assert!(!grant.allows_subscribe("spaces/other/cam"));
        let outside = reader_chain(&team, &device, "spaces/other");
        assert!(space.verify(&outside, &request(&device)).is_err());
    }

    #[test]
    fn an_expired_chain_keeps_its_code_across_principals() {
        let (team, device) = (key(1), key(2));
        let capability = MoqCapability::new().with_subscribe(prefix("spaces/b"));
        let chain = Chain::issue(
            team.as_signing_key(),
            device.public().as_verifying_key(),
            &capability,
            DEFAULT_MOUNT,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1),
        )
        .to_token();
        let principals = [
            RcanPrincipal::new(team.public()).with_root("spaces/a".parse().expect("a prefix")),
            RcanPrincipal::new(team.public()).with_root("spaces/b".parse().expect("a prefix")),
        ];
        let rejection = tokens(&principals, false)
            .verify(&chain, &request(&device))
            .expect_err("expired");
        assert!(
            matches!(rejection.code(), moq_net::Error::Expired),
            "{rejection}"
        );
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
                DEFAULT_MOUNT,
                expires,
            )
            .to_token()
        };
        let mut limited = config(&principals, false);
        limited.auth.max_token_lifetime = Duration::from_secs(7 * 24 * 3600);
        let verifier = IrohTokens::new(None, None, &limited, relay().public());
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
        let keys = KeyFile::load(&path).expect("keys").0;
        (
            key,
            IrohTokens::new(Some(keys), None, &config, relay().public()),
        )
    }

    /// Returns a JWT signed with `key`, rooted at `root`, that reads everything below it for an hour.
    fn jwt(key: &moq_auth::Key, root: &str) -> String {
        let claims = moq_auth::Claims::default()
            .with_root(root)
            .with_subscribe([Prefix::all()])
            .with_expires(Some(in_hours(1).try_into().expect("after 1970")));
        key.sign(&claims).expect("signed")
    }

    /// A chain's pull needs `read` and `use`, and a JWT never pulls.
    #[test]
    fn pulls_need_a_chain_with_the_use_verb() {
        let (team, device) = (key(1), key(2));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false).for_pulls();
        let capability = MoqCapability::new()
            .with_subscribe(prefix("live"))
            .with_pull(prefix("live/alice"));
        let chain = Chain::issue(
            team.as_signing_key(),
            device.public().as_verifying_key(),
            &capability,
            DEFAULT_MOUNT,
            in_hours(1),
        )
        .to_token();
        let pulls = verifier
            .verify(&chain, &request(&device))
            .expect("may pull")
            .grant;
        assert!(pulls.allows_subscribe("live/alice/cam"));
        assert!(!pulls.allows_subscribe("live/carol/cam"));

        let dir = tempfile::tempdir().expect("a temp dir");
        let (key, verifier) = jwt_tokens(dir.path(), config(&[], false));
        let token = jwt(&key, "");
        verifier
            .verify(&token, &request(&device))
            .expect("a JWT admits a session");
        let rejection = verifier
            .for_pulls()
            .verify(&token, &request(&device))
            .expect_err("no JWT pulls");
        assert!(rejection.reason().contains("never"), "{rejection}");
    }

    /// `--auth-own-paths tokens` adds the own paths to a JWT rooted at `/`, and not to one rooted below it.
    #[test]
    fn own_paths_reach_only_a_jwt_rooted_at_the_relay_root() {
        let device = key(2);
        let own = format!("live/{}/cam", device.public());
        let dir = tempfile::tempdir().expect("a temp dir");
        let (key, verifier) = jwt_tokens(dir.path(), config(&[], true));
        let request = PeerRequest::new(device.public(), SessionRequest::new("/"), Event::Connect);
        let whole = verifier.verify(&jwt(&key, ""), &request).expect("admitted");
        assert!(whole.grant.allows_publish(&own));
        let below = verifier
            .verify(&jwt(&key, "spaces/team"), &request)
            .expect("admitted");
        assert!(!below.grant.allows_publish(&own));
    }

    /// A client may address the last link of its chain to the relay, and to no other endpoint.
    #[test]
    fn a_chain_may_end_at_the_relay() {
        let (team, alice) = (key(1), key(2));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
        let gate_to = |audience: &SecretKey| {
            Chain::issue(
                team.as_signing_key(),
                alice.public().as_verifying_key(),
                &MoqCapability::new().with_subscribe(Prefix::all()),
                DEFAULT_MOUNT,
                in_hours(1),
            )
            .delegate(
                alice.as_signing_key(),
                audience.public().as_verifying_key(),
                SystemTime::now() + Duration::from_secs(60),
            )
            .expect("alice holds the chain")
            .to_token()
        };
        let gate = gate_to(&relay());
        verifier
            .verify(&gate_to(&key(8)), &request(&alice))
            .expect_err("addressed to another endpoint");
        verifier
            .verify(&gate, &request(&alice))
            .expect("addressed to the relay");
        verifier
            .verify(&gate, &request(&key(9)))
            .expect_err("another client");
    }

    /// A chain with a link the revocation file lists is refused.
    #[test]
    fn a_revoked_link_is_refused() {
        let (team, alice, device) = (key(1), key(2), key(3));
        let chain = Chain::issue(
            team.as_signing_key(),
            alice.public().as_verifying_key(),
            &MoqCapability::new().with_subscribe(Prefix::all()),
            DEFAULT_MOUNT,
            in_hours(2),
        )
        .delegate(
            alice.as_signing_key(),
            device.public().as_verifying_key(),
            in_hours(1),
        )
        .expect("alice holds the chain");
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("revoked");
        std::fs::write(
            &path,
            format!("{}\n", chain.link_string(0).expect("a link")),
        )
        .unwrap();
        let revoked = crate::watched::RevocationFile::load(&path).expect("readable");
        let verifier = IrohTokens::new(
            None,
            Some(Arc::new(revoked)),
            &config(&[RcanPrincipal::new(team.public())], false),
            relay().public(),
        );
        let rejection = verifier
            .verify(&chain.to_token(), &request(&device))
            .expect_err("revoked");
        assert!(rejection.reason().contains("revoked"), "{rejection}");
    }
}
