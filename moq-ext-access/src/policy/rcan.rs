//! A token verifier for rcan capability chains, bound to the peer's key.
//!
//! A chain is a sequence of rcan delegations in format version 2, each
//! carrying a capability in the resource form, see [`MoqCapability`].

use std::{
    borrow::Borrow,
    fmt,
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime},
};

use ed25519_dalek::{SigningKey, VerifyingKey};
use moq_net::{Prefix, Prefixes};
use n0_error::stack_error;
use rcan::{Authorizer, DecodeError, Delegation, Expires, InvocationError};

use self::resource::{ResourceCap, Verbs, moq_resource};
use super::{Authorization, Decision, PeerRequest, Rejection, TokenVerifier};
use crate::{Grant, PeerId, token::RCAN_CHAIN_PREFIX as CHAIN_PREFIX};

mod resource;

/// The most links a capability chain may have.
pub const MAX_LINKS: usize = 8;

/// The most bytes one encoded link of a capability chain may take.
pub const MAX_LINK_BYTES: usize = 2 * 1024;

/// The first segment of every moq resource.
///
/// The moq path `live/alice` is the resource `moq/live/alice/`. A chain may
/// carry grants on resources under another first segment, which a moq node
/// ignores.
pub const MOUNT: &str = "moq";

/// The most bytes an encoded chain may take.
const MAX_CHAIN_BYTES: usize = 1 + MAX_LINKS * (2 + MAX_LINK_BYTES);

/// An error from building or decoding a [`Chain`].
#[stack_error(derive)]
#[non_exhaustive]
pub enum ChainError {
    /// The token does not start with the prefix of an rcan chain.
    #[error("not an rcan capability chain")]
    NotAChain,
    /// The token holds no link.
    #[error("the capability chain is empty")]
    Empty,
    /// The token, or one of its links, is larger than the limits allow.
    #[error("the capability chain is too large")]
    TooLarge,
    /// The chain holds more than [`MAX_LINKS`] links, or a delegation would make it.
    #[error("the capability chain has {links} links, more than {MAX_LINKS} allow")]
    TooManyLinks {
        /// The links the chain holds or would hold.
        links: usize,
    },
    /// A link is not issued by the key the link before names, or delegates another principal's capability.
    #[error("the links of the capability chain do not follow each other from one principal")]
    Broken,
    /// The signing key is not the one the chain's last link names.
    #[error("the signing key does not hold the capability chain: its last link names another key")]
    NotHolder,
    /// The capability to delegate is wider than the chain's grant.
    #[error("the capability is wider than the one the chain grants")]
    Wider,
    /// The token is not base32, or a link or its capability does not decode.
    #[error("invalid capability chain: {reason}")]
    Malformed {
        /// Why the token does not decode.
        reason: String,
    },
    /// The signature of a link does not verify.
    #[error("a link of the capability chain has an invalid signature")]
    BadSignature,
    /// A link is an rcan auto-delegation, which names no principal.
    ///
    /// Signed once, such a link would extend any later chain that ends at
    /// its issuer, whichever principal that chain starts at. Nothing here
    /// issues one, so a chain that holds one is refused.
    #[error("a link of the capability chain is an auto-delegation, which names no principal")]
    AutoDelegation,
}

impl ChainError {
    fn malformed(reason: impl fmt::Display) -> Self {
        Self::Malformed {
            reason: reason.to_string(),
        }
    }
}

impl From<ChainError> for Rejection {
    /// Returns the rejection of a session that presented a chain that does not decode.
    fn from(err: ChainError) -> Self {
        Self::new(err.to_string())
    }
}

/// What a holder may publish, subscribe to and have a node pull, as a chain link carries it.
///
/// Each absolute prefix `P` becomes the resource `moq/P/`. Subscribing is
/// the `read` verb, publishing `write`, and pulling `use`. A node pulls only
/// where `read` and `use` hold together, since a pull makes it dial an
/// endpoint the holder chose, so a pull prefix counts only where a subscribe
/// prefix covers it. A resource without the trailing `/` names a single key,
/// which grants nothing on a moq node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MoqCapability {
    /// The paths the holder may publish.
    pub publish: Prefixes,
    /// The paths the holder may subscribe to.
    pub subscribe: Prefixes,
    /// The paths the holder may have a node pull a ticket under, with the `use` verb.
    pub pull: Prefixes,
}

impl MoqCapability {
    /// Returns a capability that grants nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a capability to publish and subscribe to every path, without pulls.
    #[must_use]
    pub fn all() -> Self {
        Self::new()
            .with_publish(Prefixes::all())
            .with_subscribe(Prefixes::all())
    }

    /// Returns this capability with `publish` as the paths the holder may publish.
    #[must_use]
    pub fn with_publish(mut self, publish: impl Into<Prefixes>) -> Self {
        self.publish = publish.into();
        self
    }

    /// Returns this capability with `subscribe` as the paths the holder may subscribe to.
    #[must_use]
    pub fn with_subscribe(mut self, subscribe: impl Into<Prefixes>) -> Self {
        self.subscribe = subscribe.into();
        self
    }

    /// Returns this capability with `pull` as the paths the holder may have a node pull under.
    ///
    /// A pull also needs subscribing to the path.
    #[must_use]
    pub fn with_pull(mut self, pull: impl Into<Prefixes>) -> Self {
        self.pull = pull.into();
        self
    }

    /// Returns the grant to subscribe and publish this capability gives.
    #[must_use]
    pub fn grant(&self) -> Grant {
        Grant {
            subscribe: self.subscribe.clone(),
            publish: self.publish.clone(),
        }
    }

    /// Returns this capability in the resource form, under `mount`.
    fn to_resource(&self, mount: &str) -> ResourceCap {
        let mut cap = ResourceCap::default();
        for (prefixes, verb) in [
            (&self.subscribe, Verbs::READ),
            (&self.publish, Verbs::WRITE),
            (&self.pull, Verbs::USE),
        ] {
            for prefix in prefixes {
                cap.grant_prefix(&moq_resource(mount, prefix), verb);
            }
        }
        cap
    }

    /// Returns what `cap` grants on the moq paths under `mount`.
    fn from_resource(cap: &ResourceCap, mount: &str) -> Self {
        Self {
            subscribe: cap.moq_prefixes(mount, Verbs::READ),
            publish: cap.moq_prefixes(mount, Verbs::WRITE),
            pull: cap.moq_prefixes(mount, Verbs::READ | Verbs::USE),
        }
    }

    /// Returns this capability limited to the paths under `root`.
    fn within(self, root: &Prefix) -> Self {
        let root = Prefixes::from(root.clone());
        Self {
            subscribe: self.subscribe.intersect(&root),
            publish: self.publish.intersect(&root),
            pull: self.pull.intersect(&root),
        }
    }
}

/// Revoked chain links, which a [`RcanVerifier`] asks about on every decision.
///
/// The verifier asks synchronously, so `is_revoked` must not block: keep the
/// set in memory and fill it from elsewhere.
pub trait Revocations: fmt::Debug + Send + Sync + 'static {
    /// Returns `true` if the link with this encoding is revoked.
    ///
    /// The encoding is rcan's, which [`Chain::link_string`] spells in base32.
    fn is_revoked(&self, link: &[u8]) -> bool;
}

/// What a [`RcanVerifier`] verifies a chain for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// A session: the grant holds the paths the chain lets the holder subscribe to and publish.
    Session,
    /// A pull: the grant's subscribe half holds the paths where the chain grants `read` and `use` together.
    Pull,
}

/// An error returned when a principal's `KEY[@ROOT]` does not parse.
#[stack_error(derive)]
#[error("principal `{text}`: {reason}")]
pub struct InvalidPrincipal {
    /// The text that was given.
    pub text: String,
    /// Why it does not parse.
    pub reason: String,
}

/// A key whose capability chains a node accepts, and the root that limits them, as `KEY[@ROOT]` names it.
///
/// The text form splits at the first `@`, which a key never holds. `KEY`
/// parses as `K`, such as an iroh public key. `ROOT` is a literal path that
/// limits what the principal's chains grant, and may start and end with
/// `/`. Without it the principal's chains may grant every path. An `@` with
/// an empty root, or `/` alone, is refused, so that an unset variable in
/// `$KEY@$ROOT` does not grant every path.
///
/// # Examples
///
/// ```
/// use moq_ext_access::policy::Principal;
///
/// let principal: Principal<String> = "team@/spaces/team/".parse()?;
/// assert_eq!(principal.key(), "team");
/// assert_eq!(principal.root().as_str(), "spaces/team");
/// assert_eq!(principal.to_string(), "team@spaces/team");
/// # Ok::<_, moq_ext_access::policy::InvalidPrincipal>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(
    try_from = "String",
    bound(deserialize = "K: FromStr, K::Err: fmt::Display")
)]
pub struct Principal<K> {
    key: K,
    root: Prefix,
}

impl<K> Principal<K> {
    /// Creates a principal whose chains may grant every path.
    #[must_use]
    pub fn new(key: K) -> Self {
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

    /// Returns the principal's key.
    pub fn key(&self) -> &K {
        &self.key
    }

    /// Returns the root that limits the principal's chains, empty for every path.
    pub fn root(&self) -> &Prefix {
        &self.root
    }
}

impl<K: fmt::Display> fmt::Display for Principal<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.root.as_str() {
            "" => write!(f, "{}", self.key),
            root => write!(f, "{}@{root}", self.key),
        }
    }
}

impl<K> FromStr for Principal<K>
where
    K: FromStr,
    K::Err: fmt::Display,
{
    type Err = InvalidPrincipal;

    /// Parses `KEY[@ROOT]`.
    ///
    /// # Errors
    ///
    /// Fails if the key does not parse as `K`, or the root is no literal path.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = |reason: String| InvalidPrincipal {
            text: text.to_owned(),
            reason,
        };
        let (key, root) = match text.split_once('@') {
            Some((key, root)) => (key, Some(root)),
            None => (text, None),
        };
        let key = key
            .parse::<K>()
            .map_err(|err| invalid(format!("the key does not parse: {err}")))?;
        let root = match root.map(|root| root.trim_matches('/')) {
            None => Prefix::all(),
            // Likely `$KEY@$ROOT` with an unset variable, which must not mean every path.
            Some("") => {
                return Err(invalid(
                    "the root after `@` is empty; leave out the `@` for every path".to_owned(),
                ));
            }
            Some(root) => root
                .parse::<Prefix>()
                .map_err(|err| invalid(format!("the root is not a literal path: {err}")))?,
        };
        Ok(Self { key, root })
    }
}

impl<K> TryFrom<String> for Principal<K>
where
    K: FromStr,
    K::Err: fmt::Display,
{
    type Error = InvalidPrincipal;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

/// Returns `text` with its control and format characters escaped, as `\n` or `\u{202e}`.
///
/// A chain comes from anyone, so text read from one, such as a path it
/// grants, must not add lines to a terminal's output or reorder it.
#[must_use]
pub fn escape_untrusted(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '"' | '\'' | '\\' => out.push(c),
            c => out.extend(c.escape_debug()),
        }
    }
    out
}

/// A [`TokenVerifier`] of rcan capability chains that a principal issued.
///
/// A chain starts with a link the principal issued, and grants the meet of
/// its links, so a later link never widens it. The chain is bound to the
/// peer the transport authenticated: its last link names the peer, so a
/// stolen chain is useless without the peer's key. The authorization
/// expires with the earliest link.
///
/// The peer id must borrow as its 32-byte ed25519 public key, as iroh's
/// `EndpointId` does.
///
/// # Examples
///
/// ```
/// use std::time::{Duration, SystemTime};
///
/// use ed25519_dalek::SigningKey;
/// use moq_ext_access::policy::{Chain, MoqCapability, RcanVerifier};
///
/// let alice = SigningKey::from_bytes(&[1; 32]);
/// let device = SigningKey::from_bytes(&[2; 32]);
/// let capability =
///     MoqCapability::new().with_publish("spaces/alice/device".parse::<moq_net::Prefix>()?);
/// let chain = Chain::issue(
///     &alice,
///     device.verifying_key(),
///     &capability,
///     SystemTime::now() + Duration::from_secs(3600),
/// );
/// // The device presents this as its token:
/// let token = chain.to_token();
///
/// // The node that shares alice's space verifies it:
/// let verifier = RcanVerifier::new(alice.verifying_key()).with_root("spaces/alice".parse()?);
/// # drop((token, verifier));
/// # Ok::<_, moq_net::InvalidPrefix>(())
/// ```
#[derive(Debug, Clone)]
pub struct RcanVerifier {
    principal: VerifyingKey,
    root: Prefix,
    revocations: Option<Arc<dyn Revocations>>,
}

impl RcanVerifier {
    /// Creates a verifier for the chains `principal` issued, over every path.
    #[must_use]
    pub fn new(principal: VerifyingKey) -> Self {
        Self {
            principal,
            root: Prefix::all(),
            revocations: None,
        }
    }

    /// Returns this verifier limited to the paths under `root`, which every grant is intersected with.
    #[must_use]
    pub fn with_root(mut self, root: Prefix) -> Self {
        self.root = root;
        self
    }

    /// Returns this verifier refusing chains that hold a link `revocations` lists.
    #[must_use]
    pub fn with_revocations(mut self, revocations: Arc<dyn Revocations>) -> Self {
        self.revocations = Some(revocations);
        self
    }

    /// Returns the principal whose chains this verifier accepts.
    #[must_use]
    pub fn principal(&self) -> VerifyingKey {
        self.principal
    }

    /// Verifies `chain` as presented by `holder`, and returns what it authorizes for `purpose`.
    ///
    /// For a [`Purpose::Session`] this is [`TokenVerifier::verify`] for a
    /// chain decoded already, so a caller that picks a verifier by
    /// [`Chain::principal`] decodes it once. A chain that grants nothing for
    /// `purpose` under the root is a rejection.
    pub fn verify_chain<H>(&self, chain: &Chain, holder: &H, purpose: Purpose) -> Decision
    where
        H: Borrow<[u8; 32]>,
    {
        let capability = self.check(chain, holder.borrow())?;
        let grant = match purpose {
            Purpose::Session => capability.grant(),
            Purpose::Pull => Grant {
                subscribe: capability.pull,
                publish: Prefixes::new(),
            },
        };
        if grant.subscribe.is_empty() && grant.publish.is_empty() {
            return Err(Rejection::new(match purpose {
                Purpose::Session => "the capability chain grants no path under the root",
                Purpose::Pull => {
                    "the capability chain allows no pulls: it grants read and use together on no path"
                }
            }));
        }
        Ok(Authorization {
            grant,
            expires: chain.expires(),
        })
    }

    /// Checks `chain` as presented by `holder`, and returns its capability under the root.
    fn check(&self, chain: &Chain, holder: &[u8; 32]) -> Result<MoqCapability, Rejection> {
        let peer = VerifyingKey::from_bytes(holder)
            .map_err(|_| Rejection::new("the holder is not an ed25519 key"))?;
        if chain.principal() != self.principal {
            return Err(Rejection::new(
                "another principal issued the capability chain",
            ));
        }
        if chain.holder() != peer {
            return Err(Rejection::new(
                "the capability chain is bound to another key than the peer's",
            ));
        }
        let proofs: Vec<&Delegation<ResourceCap>> = chain.links.iter().collect();
        // Every link permits the meet, so this checks the links' expiry, the
        // principal, the owners and the invoker.
        if let Err(err) =
            Authorizer::new(self.principal).check_invocation_from(peer, chain.meet.clone(), &proofs)
        {
            return Err(match err {
                // The chain runs from the principal to the peer, which the
                // checks above and the decoding made sure of, so only a
                // genuine chain gets this code.
                InvocationError::Expired { .. } => {
                    Rejection::new("a link of the capability chain expired")
                        .with_code(moq_net::Error::Expired)
                }
                err => Rejection::new(format!("invalid capability chain: {err:#}")),
            });
        }
        if let Some(revocations) = &self.revocations
            && let Some(index) = chain
                .links
                .iter()
                .position(|link| revocations.is_revoked(&link.encode()))
        {
            return Err(Rejection::new(format!(
                "link {} of the capability chain is revoked",
                index + 1
            )));
        }
        Ok(MoqCapability::from_resource(&chain.meet, MOUNT).within(&self.root))
    }
}

impl<P> TokenVerifier<P> for RcanVerifier
where
    P: PeerId + Borrow<[u8; 32]>,
{
    fn verify(&self, token: &str, request: &PeerRequest<P>) -> Decision {
        // Checked before decoding, which verifies every link's signature.
        if Chain::principal_of(token)? != self.principal {
            return Err(Rejection::new(
                "another principal issued the capability chain",
            ));
        }
        self.verify_chain(&token.parse()?, request.peer(), Purpose::Session)
    }
}

/// A capability chain, from the principal that issued it to the key that holds it.
///
/// Decoding checks the shape of the chain and every signature, but not
/// expiry or who presents it: a [`RcanVerifier`] checks those. A peer
/// presents it as a [`to_token`](Self::to_token), and a chain file holds
/// its [`to_bytes`](Self::to_bytes).
///
/// # Examples
///
/// ```
/// use std::time::{Duration, SystemTime};
///
/// use ed25519_dalek::SigningKey;
/// use moq_ext_access::policy::{Chain, MoqCapability};
///
/// let team = SigningKey::from_bytes(&[1; 32]);
/// let alice = SigningKey::from_bytes(&[2; 32]);
/// let camera = SigningKey::from_bytes(&[3; 32]);
/// let member = MoqCapability::new().with_subscribe(moq_net::Prefix::all());
/// let in_days = |days: u64| SystemTime::now() + Duration::from_secs(days * 24 * 3600);
/// let to_alice = Chain::issue(&team, alice.verifying_key(), &member, in_days(30));
/// // Alice hands the same grant on to her camera, for a day.
/// let to_camera = to_alice
///     .delegate(&alice, camera.verifying_key(), None, in_days(1))
///     .expect("alice holds the chain");
/// let token = to_camera.to_token();
/// assert_eq!(token.parse::<Chain>().expect("decodes"), to_camera);
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Chain {
    links: Vec<Delegation<ResourceCap>>,
    /// What every link grants, which the chain grants.
    meet: ResourceCap,
}

/// One link of a [`Chain`], as [`Chain::describe`] shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LinkSummary {
    /// The key that signed the link.
    pub issuer: VerifyingKey,
    /// The key the link names, which holds the chain next.
    pub audience: VerifyingKey,
    /// When the link stops being valid, or `None` if it never does.
    pub expires: Option<SystemTime>,
    /// The link's grants that name moq paths, in the text form, such as `read,write:moq/live/`.
    pub grants: Vec<String>,
    /// The link's grants that name no moq path, which a moq node ignores.
    pub foreign: Vec<String>,
}

impl Chain {
    /// Returns a chain of one link: `principal` issues `capability` to `to`.
    ///
    /// The link is valid through the second of `expires`.
    #[must_use]
    pub fn issue(
        principal: &SigningKey,
        to: VerifyingKey,
        capability: &MoqCapability,
        expires: SystemTime,
    ) -> Self {
        let cap = capability.to_resource(MOUNT);
        let link = Delegation::issue(principal, to, &cap, link_expiry(expires));
        Self {
            links: vec![link],
            meet: cap,
        }
    }

    /// Returns this chain with one more link, from its holder to `to`, that passes on `capability`.
    ///
    /// With `None` the link passes on the chain's whole grant, including
    /// grants on resources outside [`MOUNT`].
    ///
    /// # Errors
    ///
    /// Fails with [`ChainError::NotHolder`] if `holder` is not the key the
    /// last link names, with [`ChainError::TooManyLinks`] if the chain
    /// already has [`MAX_LINKS`] links, and with [`ChainError::Wider`] if
    /// `capability` grants more than the chain.
    pub fn delegate(
        &self,
        holder: &SigningKey,
        to: VerifyingKey,
        capability: Option<&MoqCapability>,
        expires: SystemTime,
    ) -> Result<Self, ChainError> {
        let cap = match capability {
            Some(capability) => capability.to_resource(MOUNT),
            None => self.meet.clone(),
        };
        if !self.meet.permits(&cap) {
            return Err(ChainError::Wider);
        }
        if self.links.len() >= MAX_LINKS {
            return Err(ChainError::TooManyLinks {
                links: self.links.len() + 1,
            });
        }
        if holder.verifying_key() != self.holder() {
            return Err(ChainError::NotHolder);
        }
        let link = Delegation::delegate(holder, to, self.principal(), &cap, link_expiry(expires));
        let mut links = self.links.clone();
        links.push(link);
        Ok(Self {
            links,
            meet: self.meet.meet(&cap),
        })
    }

    /// Returns the key that issued the first link.
    #[must_use]
    pub fn principal(&self) -> VerifyingKey {
        *self.links[0].issuer()
    }

    /// Returns the key the last link names, which holds the chain.
    #[must_use]
    pub fn holder(&self) -> VerifyingKey {
        *self.links[self.links.len() - 1].audience()
    }

    /// Returns how many links the chain has, at least one.
    #[must_use]
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    /// Returns when the chain stops authorizing, or `None` if no link expires.
    ///
    /// rcan's expiry names the last second a link is valid, so the chain
    /// expires one second after its earliest link's.
    #[must_use]
    pub fn expires(&self) -> Option<SystemTime> {
        self.links
            .iter()
            .filter_map(|link| expiry_time(link.expires()))
            .min()
    }

    /// Returns when the chain's last link to expire stops being valid, or `None` if a link never expires.
    ///
    /// A link whose expiry the system clock cannot hold counts as one that
    /// never expires.
    ///
    /// The chain stops authorizing at [`expires`](Self::expires), but each
    /// link holder can keep delegating until its own link expires. A bound on
    /// how long a token may live must therefore hold for this one.
    #[must_use]
    pub fn latest_expiry(&self) -> Option<SystemTime> {
        self.links
            .iter()
            .map(|link| expiry_time(link.expires()))
            .try_fold(SystemTime::UNIX_EPOCH, |latest, expires| {
                expires.map(|expires| latest.max(expires))
            })
    }

    /// Returns what the chain grants on moq paths: the meet of all links.
    #[must_use]
    pub fn capability(&self) -> MoqCapability {
        MoqCapability::from_resource(&self.meet, MOUNT)
    }

    /// Returns each link, with its grants in the text form, for display.
    #[must_use]
    pub fn describe(&self) -> Vec<LinkSummary> {
        self.links
            .iter()
            .map(|link| {
                let (grants, foreign): (Vec<_>, Vec<_>) = link
                    .capability()
                    .spell(MOUNT)
                    .into_iter()
                    .partition(|(_, moq)| *moq);
                LinkSummary {
                    issuer: *link.issuer(),
                    audience: *link.audience(),
                    expires: expiry_time(link.expires()),
                    grants: grants.into_iter().map(|(text, _)| text).collect(),
                    foreign: foreign.into_iter().map(|(text, _)| text).collect(),
                }
            })
            .collect()
    }

    /// Returns the link at `index`, counting from zero, as a revocation list names it.
    ///
    /// That is the lowercase, unpadded base32 of the link's encoding, which
    /// [`Revocations::is_revoked`] gets decoded.
    #[must_use]
    pub fn link_string(&self, index: usize) -> Option<String> {
        self.links.get(index).map(Delegation::encode_string)
    }

    /// Decodes a link as [`link_string`](Self::link_string) spells it, in any case, and returns its encoding.
    ///
    /// The encoding is what [`Revocations::is_revoked`] gets. The text must
    /// be the whole link and nothing else, and its signature must verify, so
    /// a revocation list with a typo, a pasted token or a trailing comment
    /// is refused rather than read as some other link.
    ///
    /// # Errors
    ///
    /// Fails with the [`ChainError`] that names the problem, such as
    /// [`ChainError::BadSignature`].
    pub fn parse_link(text: &str) -> Result<Vec<u8>, ChainError> {
        let bytes = data_encoding::BASE32_NOPAD_NOCASE
            .decode(text.as_bytes())
            .map_err(|err| ChainError::malformed(format!("not a base32 link: {err}")))?;
        if bytes.len() > MAX_LINK_BYTES {
            return Err(ChainError::TooLarge);
        }
        let link = Delegation::<ResourceCap>::decode(&bytes).map_err(decode_error)?;
        Ok(link.encode())
    }

    /// Returns the chain as a token: `rcan2:` and the lowercase, unpadded base32 of [`to_bytes`](Self::to_bytes).
    #[must_use]
    pub fn to_token(&self) -> String {
        let encoded = data_encoding::BASE32_NOPAD
            .encode(&self.to_bytes())
            .to_ascii_lowercase();
        format!("{CHAIN_PREFIX}{encoded}")
    }

    /// Returns the binary form: the postcard sequence of the encoded links.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&self.links).expect("encoding into a vec cannot fail")
    }

    /// Decodes the binary form, within the size limits.
    ///
    /// # Errors
    ///
    /// Fails with the [`ChainError`] that names the first problem.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ChainError> {
        if bytes.len() > MAX_CHAIN_BYTES {
            return Err(ChainError::TooLarge);
        }
        let (raw, rest) = postcard::take_from_bytes::<Vec<&[u8]>>(bytes)
            .map_err(|err| ChainError::malformed(format!("not a sequence of links: {err}")))?;
        if !rest.is_empty() {
            return Err(ChainError::malformed("trailing bytes after the last link"));
        }
        if raw.is_empty() {
            return Err(ChainError::Empty);
        }
        if raw.len() > MAX_LINKS {
            return Err(ChainError::TooManyLinks { links: raw.len() });
        }
        if raw.iter().any(|link| link.len() > MAX_LINK_BYTES) {
            return Err(ChainError::TooLarge);
        }
        let links = raw
            .into_iter()
            .map(|link| Delegation::<ResourceCap>::decode(link).map_err(decode_error))
            .collect::<Result<Vec<_>, _>>()?;
        let principal = links[0].issuer();
        let follows = links
            .windows(2)
            .all(|pair| pair[1].issuer() == pair[0].audience());
        if links.iter().any(|link| link.capability_owner().is_none()) {
            return Err(ChainError::AutoDelegation);
        }
        let owned = links
            .iter()
            .all(|link| link.capability_owner() == Some(principal));
        if !follows || !owned {
            return Err(ChainError::Broken);
        }
        let meet = links
            .iter()
            .map(Delegation::capability)
            .reduce(|meet, cap| meet.meet(&cap))
            .expect("a chain has a link");
        Ok(Self { links, meet })
    }

    /// Returns the key that issued the first link of the chain `token`, without verifying a signature.
    ///
    /// A verifier refuses a chain of a principal it does not know with this,
    /// before decoding it verifies every link's signature. The key is only a
    /// claim until the chain decodes.
    ///
    /// # Errors
    ///
    /// Fails as decoding does for a token that is not a chain, too large,
    /// empty or malformed up to its first link's issuer.
    pub fn principal_of(token: &str) -> Result<VerifyingKey, ChainError> {
        let bytes = token_bytes(token)?;
        if bytes.len() > MAX_CHAIN_BYTES {
            return Err(ChainError::TooLarge);
        }
        let (raw, _) = postcard::take_from_bytes::<Vec<&[u8]>>(&bytes)
            .map_err(|err| ChainError::malformed(format!("not a sequence of links: {err}")))?;
        let first = raw.first().ok_or(ChainError::Empty)?;
        // An encoded link is its version byte 2, then the issuer's key.
        let issuer = match first.split_first() {
            Some((2, rest)) => rest
                .get(..32)
                .and_then(|key| <[u8; 32]>::try_from(key).ok()),
            _ => None,
        }
        .ok_or_else(|| ChainError::malformed("the first link names no issuer"))?;
        VerifyingKey::from_bytes(&issuer)
            .map_err(|_| ChainError::malformed("the first link's issuer is not an ed25519 key"))
    }

    /// Reports whether `token` starts like a chain, without decoding it.
    #[must_use]
    pub fn is_chain(token: &str) -> bool {
        token.starts_with(CHAIN_PREFIX)
    }
}

impl fmt::Debug for Chain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let grants: Vec<String> = self
            .meet
            .spell(MOUNT)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        f.debug_struct("Chain")
            .field("links", &self.links.len())
            .field("grants", &grants)
            .finish()
    }
}

impl fmt::Display for Chain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_token())
    }
}

impl From<Chain> for moq_net::auth::Token {
    /// Returns the chain's [token form](Chain::to_token), to present to a relay.
    fn from(chain: Chain) -> Self {
        Self::from(&chain)
    }
}

impl From<&Chain> for moq_net::auth::Token {
    /// Returns the chain's [token form](Chain::to_token), to present to a relay.
    fn from(chain: &Chain) -> Self {
        chain
            .to_token()
            .parse()
            .expect("a chain token has its prefix, so it is not empty")
    }
}

impl FromStr for Chain {
    type Err = ChainError;

    /// Decodes a token from [`to_token`](Chain::to_token), in either case, as [`from_bytes`](Chain::from_bytes) does.
    fn from_str(token: &str) -> Result<Self, Self::Err> {
        Self::from_bytes(&token_bytes(token)?)
    }
}

/// Returns the binary form of a chain token, within the size limits.
fn token_bytes(token: &str) -> Result<Vec<u8>, ChainError> {
    let encoded = token
        .strip_prefix(CHAIN_PREFIX)
        .ok_or(ChainError::NotAChain)?;
    if encoded.len() > data_encoding::BASE32_NOPAD.encode_len(MAX_CHAIN_BYTES) {
        return Err(ChainError::TooLarge);
    }
    data_encoding::BASE32_NOPAD_NOCASE
        .decode(encoded.as_bytes())
        .map_err(|err| ChainError::malformed(format!("not base32: {err}")))
}

/// Maps rcan's error from decoding one link.
fn decode_error(err: DecodeError) -> ChainError {
    match err {
        DecodeError::InvalidSignature { .. } => ChainError::BadSignature,
        DecodeError::WrongCapability { .. } => ChainError::malformed(
            "a link's capability is not in the resource form, or of an unknown version",
        ),
        err => ChainError::malformed(err),
    }
}

/// Returns the rcan expiry of a link valid through the second of `at`.
fn link_expiry(at: SystemTime) -> Expires {
    Expires::At(
        at.duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
    )
}

/// Returns when a link with `expires` stops being valid, one second after the last it names.
fn expiry_time(expires: &Expires) -> Option<SystemTime> {
    match expires {
        Expires::Never => None,
        Expires::At(secs) => {
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs.saturating_add(1)))
        }
    }
}

#[cfg(test)]
mod tests;
