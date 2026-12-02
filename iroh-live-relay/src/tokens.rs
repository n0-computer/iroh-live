//! The relay's token verifier for iroh clients: JWTs and rcan capability chains.

use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    fmt,
    str::FromStr,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime},
};

use iroh::{EndpointId, PublicKey};
use moq_ext_access::policy::{
    Authorization, Chain, ChainError, Decision, PeerRequest, RcanVerifier, Rejection, Revocations,
    TokenVerifier,
};
use moq_net::Prefix;
use n0_error::e;
use tracing::debug;

use crate::{Config, Error, iroh_sessions::own_paths, keys::KeyFile};

/// A key whose rcan capability chains the relay accepts, and the root that limits them.
///
/// The flag form is `KEY[@ROOT]`, as `--rcan-principal` takes it: the key in
/// endpoint id form, and a literal path without `*` or `**`. Without a root,
/// the principal's chains may grant anything on the relay. With one, a
/// chain's grant is limited to the paths at or below it.
///
/// # Examples
///
/// ```
/// use iroh_live_relay::RcanPrincipal;
///
/// let team = iroh::SecretKey::generate().public();
/// let whole_relay = RcanPrincipal::new(team);
/// let one_space = RcanPrincipal::new(team).with_root("spaces/team");
/// let parsed: RcanPrincipal = format!("{team}@spaces/team").parse()?;
/// assert_eq!(parsed, one_space);
/// assert_eq!(whole_relay.to_string(), team.to_string());
/// # Ok::<_, iroh_live_relay::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct RcanPrincipal {
    key: PublicKey,
    root: String,
}

impl RcanPrincipal {
    /// Creates a principal whose chains may grant anything on the relay.
    #[must_use]
    pub fn new(key: PublicKey) -> Self {
        Self {
            key,
            root: String::new(),
        }
    }

    /// Returns this principal with its chains' grants limited to the paths at or below `root`.
    ///
    /// The relay refuses to start with a root that holds a wildcard or is
    /// not a valid path.
    #[must_use]
    pub fn with_root(mut self, root: impl Into<String>) -> Self {
        self.root = root.into();
        self
    }

    /// Returns the principal's public key.
    #[must_use]
    pub fn key(&self) -> PublicKey {
        self.key
    }

    /// Returns the root that limits the principal's chains, empty for the whole relay.
    #[must_use]
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Returns the root without its outer slashes, or why it is no valid root.
    pub(crate) fn checked_root(&self) -> Result<String, Error> {
        let root = self.root.trim_matches('/');
        let invalid = |why: &str| {
            e!(Error::AccessConfig {
                message: format!("--rcan-principal `{self}`: {why}"),
            })
        };
        if root.contains('*') {
            return Err(invalid("a root is a literal path, without * or **"));
        }
        if root.contains('\\') {
            return Err(invalid("a root holds no `\\`"));
        }
        if !root.is_empty() {
            moq_net::Path::new(root)
                .map_err(|err| invalid(&format!("the root is not a valid path: {err}")))?;
        }
        Ok(root.to_owned())
    }

    /// Reports whether the principal's chains may grant anything on the relay.
    pub(crate) fn at_relay_root(&self) -> bool {
        self.root.trim_matches('/').is_empty()
    }
}

impl fmt::Display for RcanPrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.root.as_str() {
            "" => write!(f, "{}", self.key),
            root => write!(f, "{}@{root}", self.key),
        }
    }
}

impl FromStr for RcanPrincipal {
    type Err = Error;

    /// Parses `KEY[@ROOT]`, splitting at the first `@`, which a key never holds.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (key, root) = value.split_once('@').unwrap_or((value, ""));
        let key = key.parse::<PublicKey>().map_err(|err| {
            e!(Error::AccessConfig {
                message: format!(
                    "--rcan-principal `{value}`: the key is not an endpoint id: {err}"
                ),
            })
        })?;
        let principal = Self::new(key).with_root(root);
        principal.checked_root()?;
        Ok(principal)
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
/// A token that starts with `rcan2:` is a capability chain. The relay reads
/// its first issuer before any signature and asks only the principals with
/// that key, so a chain from no principal costs no signature check. The
/// first principal that accepts it decides. Any other token is a JWT, which
/// the key file checks. A token of a kind the relay has no verifier for is a
/// rejection, so a client cannot get the anonymous rules by sending one.
///
/// Every token must expire, unless `--allow-unexpiring-tokens` is set, and
/// for a chain that holds for every link. A token valid for longer than
/// `--max-token-lifetime` is refused. A chain may also be bound to the relay
/// itself, once [`set_relay_id`](Self::set_relay_id) names the relay's
/// endpoint id: its last link names the relay, and the client signed it.
///
/// Built by [`Config::iroh_tokens`](crate::Config::iroh_tokens), which
/// applies the config's token settings. Wrap it in a
/// [`Verify`](moq_ext_access::policy::Verify) to use it as a policy.
#[derive(derive_more::Debug, Clone)]
pub struct IrohTokens {
    keys: Option<KeyFile>,
    /// Whether a verified JWT also lets the client publish at its own paths.
    keys_own_paths: bool,
    /// The principals' verifiers, by the principal's key.
    principals: BTreeMap<[u8; 32], Vec<Principal>>,
    /// Whether a token that never expires is accepted.
    allow_unexpiring: bool,
    /// The longest a token may stay valid from the time it is presented.
    max_lifetime: Duration,
    /// Whether this verifier decides pulls rather than sessions.
    pulls: bool,
    /// Whether a JWT may make the relay pull, where it reads the ticket's path.
    jwt_pulls: bool,
    /// The relay's endpoint id, which a client may address the last link of its chain to.
    relay_id: Arc<OnceLock<EndpointId>>,
    /// The chains decoded last, by their token, so the decisions about one session decode it once.
    #[debug(skip)]
    decoded: Arc<Mutex<Decoded>>,
}

/// How many decoded chains [`IrohTokens`] keeps.
const DECODED: usize = 16;

/// The chains an [`IrohTokens`] decoded last, with their tokens, oldest first.
type Decoded = VecDeque<(String, Arc<Chain>)>;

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
    /// With `--auth-own-paths`, a verified JWT, and a chain from a principal
    /// at the relay root, also lets the client publish at its own paths. A
    /// principal rooted below the relay root never adds them. A chain that
    /// holds a link `revoked` lists is refused.
    pub(crate) fn new(
        keys: Option<KeyFile>,
        revoked: Option<Arc<dyn Revocations>>,
        config: &Config,
    ) -> Result<Self, Error> {
        let mount = config.checked_mount()?;
        let mut by_key: BTreeMap<[u8; 32], Vec<Principal>> = BTreeMap::new();
        for principal in &config.rcan_principals {
            let root = principal.checked_root()?;
            let root: Prefix = root.parse().map_err(|err| {
                e!(Error::AccessConfig {
                    message: format!("--rcan-principal `{principal}`: {err}"),
                })
            })?;
            let mut verifier = RcanVerifier::new(principal.key.as_verifying_key())
                .with_root(root)
                .with_mount(mount.clone());
            if let Some(revoked) = &revoked {
                verifier = verifier.with_revocations(revoked.clone());
            }
            by_key
                .entry(*principal.key.as_bytes())
                .or_default()
                .push(Principal {
                    verifier,
                    own_paths: config.auth_own_paths && principal.at_relay_root(),
                });
        }
        Ok(Self {
            keys,
            keys_own_paths: config.auth_own_paths,
            principals: by_key,
            allow_unexpiring: config.allow_unexpiring_tokens,
            max_lifetime: config.max_token_lifetime,
            pulls: false,
            jwt_pulls: config.auth_key_pulls,
            relay_id: Arc::new(OnceLock::new()),
            decoded: Arc::new(Mutex::new(VecDeque::with_capacity(DECODED))),
        })
    }

    /// Returns this verifier deciding pulls instead of sessions.
    ///
    /// Its grant's subscribe half holds the paths a token lets its holder
    /// have the relay pull a ticket under: where a chain grants `read` and
    /// `use` together, and, with `--auth-key-pulls`, what a JWT reads. A JWT
    /// is refused without it. The clone shares the relay id and the decoded
    /// chains with this one.
    pub(crate) fn for_pulls(&self) -> Self {
        Self {
            pulls: true,
            ..self.clone()
        }
    }

    /// Accepts chains whose last link the client addressed to `id`, the relay's endpoint id.
    ///
    /// The client must have signed that link. Every clone of this verifier
    /// sees it, and only the first call counts.
    pub fn set_relay_id(&self, id: EndpointId) {
        self.relay_id.set(id).ok();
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
        if self.pulls && !self.jwt_pulls {
            return Err(Rejection::new(
                "a JWT does not let a session make this relay pull; the relay allows it with \
                 --auth-key-pulls",
            ));
        }
        Ok((keys.verify(token, request)?, self.keys_own_paths))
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
        let chain = self.decode(token)?;
        if !self.allow_unexpiring && !chain.every_link_expires() {
            return Err(Rejection::new(
                "a link of the chain never expires, which this relay refuses without \
                 --allow-unexpiring-tokens",
            ));
        }
        let relay_id = self.relay_id.get();
        let (mut expired, mut last) = (None, None);
        for principal in candidates {
            let verifier = match relay_id {
                Some(id) => Cow::Owned(
                    principal
                        .verifier
                        .clone()
                        .with_service(id.as_verifying_key()),
                ),
                None => Cow::Borrowed(&principal.verifier),
            };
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

    /// Decodes `token`, or returns the chain decoded from it before.
    ///
    /// A session that names a ticket is decided up to three times with one
    /// token, and only the first decodes it and checks its signatures.
    fn decode(&self, token: &str) -> Result<Arc<Chain>, ChainError> {
        if let Some((_, chain)) = self
            .decoded
            .lock()
            .expect("poisoned")
            .iter()
            .find(|(decoded, _)| decoded == token)
        {
            return Ok(chain.clone());
        }
        let chain = Arc::new(token.parse::<Chain>()?);
        let mut decoded = self.decoded.lock().expect("poisoned");
        if decoded.len() == DECODED {
            decoded.pop_front();
        }
        decoded.push_back((token.to_owned(), chain.clone()));
        Ok(chain)
    }

    /// Refuses `authorization` if its token never expires, or stays valid for longer than allowed.
    fn check_lifetime(&self, authorization: &Authorization) -> Result<(), Rejection> {
        let Some(expires) = authorization.expires else {
            if self.allow_unexpiring {
                return Ok(());
            }
            return Err(Rejection::new(
                "the token never expires, which this relay refuses without --allow-unexpiring-tokens",
            ));
        };
        check_lifetime(expires, self.max_lifetime).map_err(Rejection::new)
    }
}

/// Refuses an expiry further than `max` from now, as `--max-token-lifetime` does.
///
/// A chain's expiry is one second after the last second its earliest link
/// names, so one second of slack keeps a chain signed for exactly `max` valid.
pub(crate) fn check_lifetime(expires: SystemTime, max: Duration) -> Result<(), String> {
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
        self.check_lifetime(&authorization)?;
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

    /// Returns a config with `principals`, and with `--auth-own-paths` if `own_paths`.
    fn config(principals: &[RcanPrincipal], own_paths: bool) -> Config {
        Config {
            rcan_principals: principals.to_vec(),
            auth_own_paths: own_paths,
            ..Config::default()
        }
    }

    fn tokens(principals: &[RcanPrincipal], own_paths: bool) -> IrohTokens {
        IrohTokens::new(None, None, &config(principals, own_paths)).expect("valid principals")
    }

    #[test]
    fn rcan_principals_parse() {
        let team = key(1).public();
        let whole: RcanPrincipal = team.to_string().parse().expect("a key");
        assert_eq!(whole, RcanPrincipal::new(team));
        assert!(whole.at_relay_root());
        let space: RcanPrincipal = format!("{team}@spaces/team").parse().expect("a root");
        assert_eq!(space.root(), "spaces/team");
        assert_eq!(space.to_string(), format!("{team}@spaces/team"));
        assert_eq!(space.to_string().parse::<RcanPrincipal>().unwrap(), space);
        let slashed: RcanPrincipal = format!("{team}@/spaces/team/").parse().expect("slashes");
        assert_eq!(slashed.checked_root().unwrap(), "spaces/team");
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
        let a = RcanPrincipal::new(team.public()).with_root("spaces/a");
        let b = RcanPrincipal::new(team.public()).with_root("spaces/b");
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
            &[RcanPrincipal::new(team.public()).with_root("spaces/team")],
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
            RcanPrincipal::new(team.public()).with_root("spaces/a"),
            RcanPrincipal::new(team.public()).with_root("spaces/b"),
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
            &[RcanPrincipal::new(team.public()).with_root("spaces/team")],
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
        limited.max_token_lifetime = Duration::from_secs(7 * 24 * 3600);
        let verifier = IrohTokens::new(None, None, &limited).expect("valid");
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

    /// The decoded chain is kept, so one session's decisions decode it once.
    #[test]
    fn a_chain_is_decoded_once_for_its_decisions() {
        let (team, device) = (key(1), key(2));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
        let pulls = verifier.for_pulls();
        let chain = reader_chain(&team, &device, "live");
        verifier
            .verify(&chain, &request(&device))
            .expect("admitted");
        pulls
            .verify(&chain, &request(&device))
            .expect_err("a reader may not pull");
        assert_eq!(verifier.decoded.lock().unwrap().len(), 1);
        let debug = format!("{verifier:?}");
        assert!(!debug.contains(&chain), "the cached token leaks: {debug}");
    }

    /// A limit past the clock's range admits any expiry, without overflowing.
    #[test]
    fn the_longest_lifetime_limit_does_not_overflow() {
        check_lifetime(in_hours(24), Duration::MAX).expect("within the limit");
    }

    /// A chain's pull needs `read` and `use`, and a JWT pulls only with `--auth-key-pulls`.
    #[test]
    fn pulls_need_the_use_verb_or_the_operators_consent() {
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

        // Without a key file every JWT is refused; with one, only with the flag.
        let keys = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        let path =
            std::env::temp_dir().join(format!("iroh-live-relay-pull-keys-{}.jwk", key(3).public()));
        keys.to_file(&path).expect("writes the key");
        let claims = moq_auth::Claims::default()
            .with_subscribe([Prefix::all()])
            .with_expires(Some(
                (SystemTime::now() + Duration::from_secs(3600))
                    .try_into()
                    .expect("after 1970"),
            ));
        let jwt = keys.sign(&claims).expect("signed");
        let mut config = config(&[], false);
        config.auth_key = Some(path.clone());
        let without = IrohTokens::new(Some(KeyFile::load(&path).expect("keys")), None, &config)
            .expect("valid");
        without
            .verify(&jwt, &request(&device))
            .expect("a JWT admits a session");
        let rejection = without
            .for_pulls()
            .verify(&jwt, &request(&device))
            .expect_err("no JWT pulls");
        assert!(
            rejection.reason().contains("--auth-key-pulls"),
            "{rejection}"
        );
        config.auth_key_pulls = true;
        let with = IrohTokens::new(Some(KeyFile::load(&path).expect("keys")), None, &config)
            .expect("valid");
        let pulls = with
            .for_pulls()
            .verify(&jwt, &request(&device))
            .expect("JWT pulls allowed")
            .grant;
        assert!(pulls.allows_subscribe("live/alice/cam"));
        std::fs::remove_file(&path).ok();
    }

    /// With the relay's id set, a client may address the last link of its chain to the relay.
    #[test]
    fn a_chain_may_end_at_the_relay() {
        let (team, alice, relay) = (key(1), key(2), key(7));
        let verifier = tokens(&[RcanPrincipal::new(team.public())], false);
        let gate = Chain::issue(
            team.as_signing_key(),
            alice.public().as_verifying_key(),
            &MoqCapability::new().with_subscribe(Prefix::all()),
            DEFAULT_MOUNT,
            in_hours(1),
        )
        .delegate(
            alice.as_signing_key(),
            relay.public().as_verifying_key(),
            SystemTime::now() + Duration::from_secs(60),
        )
        .expect("alice holds the chain")
        .to_token();
        verifier
            .verify(&gate, &request(&alice))
            .expect_err("the relay's id is not set");
        verifier.set_relay_id(relay.public());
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
        let path =
            std::env::temp_dir().join(format!("iroh-live-relay-revoked-{}", key(4).public()));
        std::fs::write(
            &path,
            format!("{}\n", chain.link_string(0).expect("a link")),
        )
        .unwrap();
        let revoked = crate::revoked::RevocationFile::load(&path).expect("readable");
        let verifier = IrohTokens::new(
            None,
            Some(Arc::new(revoked)),
            &config(&[RcanPrincipal::new(team.public())], false),
        )
        .expect("valid");
        let rejection = verifier
            .verify(&chain.to_token(), &request(&device))
            .expect_err("revoked");
        assert!(rejection.reason().contains("revoked"), "{rejection}");
        std::fs::remove_file(&path).ok();
    }
}
