//! A token verifier for rcan capability chains, bound to the peer's key.
//!
//! A chain is a sequence of rcan delegations in format version 2. Each link
//! carries a capability in the resource form, see [`MoqCapability`]: verbs
//! over byte ranges of resource names, where the moq path `P` is the resource
//! `<mount>/P/`.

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

use self::resource::{ResourceCap, Verb, moq_resource};
use super::{Authorization, Decision, PeerRequest, Rejection, TokenVerifier};
use crate::{Grant, PeerId};

mod resource;

/// The most links a capability chain may have.
pub const MAX_LINKS: usize = 8;

/// The most bytes one encoded link of a capability chain may take.
pub const MAX_LINK_BYTES: usize = 2 * 1024;

/// The first segment of every moq resource, unless a verifier names another.
///
/// The moq path `live/alice` is the resource `moq/live/alice/`.
pub const DEFAULT_MOUNT: &str = "moq";

/// The prefix of a capability chain token.
///
/// The `2` names rcan's delegation format version 2, which this crate reads.
const CHAIN_PREFIX: &str = "rcan2:";

/// The prefix of a chain token in rcan's version-1 format, which this crate refuses.
const V1_PREFIX: &str = "rcan1:";

/// The most bytes an encoded chain may take: the link count and [`MAX_LINKS`] links with their lengths.
const MAX_CHAIN_BYTES: usize = 1 + MAX_LINKS * (2 + MAX_LINK_BYTES);

/// An error from building or decoding a [`Chain`].
#[stack_error(derive)]
#[non_exhaustive]
pub enum ChainError {
    /// The token does not start with the prefix of an rcan chain.
    #[error("not an rcan capability chain")]
    NotAChain,
    /// The token is a chain in rcan's version-1 format.
    #[error("an rcan version 1 chain, which is no longer accepted: issue a new chain")]
    Version1,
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
}

impl ChainError {
    /// Returns a [`ChainError::Malformed`] with `reason`.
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
/// A builder over the resource form: each prefix `P` becomes the resource
/// `<mount>/P/`, the empty prefix the resource `<mount>/`. Subscribing is the
/// `read` verb, publishing `write`, and pulling `use`. A node pulls a ticket
/// for a holder only where it has `read` and `use` together, so a pull prefix
/// counts only where a subscribe prefix covers it too. Prefixes are absolute
/// paths. Build one with [`new`](Self::new) and the `with_*` methods.
///
/// The resource `<mount>/P` without the trailing `/` names a single key, which
/// is no moq path, so a grant in that form grants nothing on a moq node.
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
    /// A pull also needs subscribing to the path, see the type's docs.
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
            (&self.subscribe, Verb::Read),
            (&self.publish, Verb::Write),
            (&self.pull, Verb::Use),
        ] {
            for prefix in prefixes {
                cap.grant_prefix(&moq_resource(mount, prefix), verb);
            }
        }
        cap
    }

    /// Returns what `cap` grants on the moq paths under `mount`.
    ///
    /// A pull needs `read` and `use` together.
    fn from_resource(cap: &ResourceCap, mount: &str) -> Self {
        Self {
            subscribe: cap.moq_prefixes(mount, Verb::Read),
            publish: cap.moq_prefixes(mount, Verb::Write),
            pull: cap.moq_prefixes(mount, Verb::Read | Verb::Use),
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

/// Revoked chain links, read synchronously on each decision.
///
/// A [`RcanVerifier`] with revocations refuses a chain that holds a revoked
/// link. Keep the set in memory and fill it from elsewhere, such as a
/// background task that follows a revocation list: the verifier asks on every
/// decision, so `is_revoked` must not block.
pub trait Revocations: fmt::Debug + Send + Sync + 'static {
    /// Returns `true` if the link with this encoding is revoked.
    ///
    /// The encoding is rcan's, of one link, as [`Chain::link_string`] spells
    /// it in base32.
    fn is_revoked(&self, link: &[u8]) -> bool;
}

/// A [`TokenVerifier`] of rcan capability chains that a principal issued.
///
/// The principal is the key whose space the verifier shares, such as a
/// node's own key or an app's account key. A chain starts with a link the
/// principal issued, and each later link delegates it on, up to [`MAX_LINKS`]
/// links. The chain grants the meet of its links: what every link grants.
/// A later link that names more than the links before it grants no more.
///
/// The chain is bound to the peer that presents it, as the transport
/// authenticated it, in one of two forms. Either its last link names the
/// peer, or, with [`with_service`](Self::with_service), the peer signed its
/// last link and addressed it to the service's key, such as a relay's
/// endpoint id. Either way a stolen chain is useless without the peer's key.
///
/// A valid chain admits the peer with the moq grant of its meet, under the
/// verifier's mount and within its root. The authorization expires with the
/// earliest link: rcan names the last second a link is valid, so the
/// authorization expires one second after it.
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
/// use moq_ext_access::policy::{Chain, DEFAULT_MOUNT, MoqCapability, RcanVerifier};
///
/// let alice = SigningKey::from_bytes(&[1; 32]);
/// let device = SigningKey::from_bytes(&[2; 32]);
/// let capability =
///     MoqCapability::new().with_publish("spaces/alice/device".parse::<moq_net::Prefix>()?);
/// let chain = Chain::issue(
///     &alice,
///     device.verifying_key(),
///     &capability,
///     DEFAULT_MOUNT,
///     SystemTime::now() + Duration::from_secs(3600),
/// );
/// // The device presents this as its token:
/// let token = chain.to_token();
///
/// // The node that shares alice's space verifies it:
/// let verifier =
///     RcanVerifier::new(alice.verifying_key()).with_root("spaces/alice".parse()?);
/// # drop((token, verifier));
/// # Ok::<_, moq_net::InvalidPrefix>(())
/// ```
#[derive(Debug, Clone)]
pub struct RcanVerifier {
    principal: VerifyingKey,
    root: Prefix,
    mount: String,
    service: Option<VerifyingKey>,
    revocations: Option<Arc<dyn Revocations>>,
}

impl RcanVerifier {
    /// Creates a verifier for the chains `principal` issued, over every path under [`DEFAULT_MOUNT`].
    #[must_use]
    pub fn new(principal: VerifyingKey) -> Self {
        Self {
            principal,
            root: Prefix::all(),
            mount: DEFAULT_MOUNT.to_owned(),
            service: None,
            revocations: None,
        }
    }

    /// Returns this verifier limited to the paths under `root`.
    ///
    /// A chain's grant is intersected with `root`, so a chain that grants
    /// paths outside it gets only the paths inside it.
    #[must_use]
    pub fn with_root(mut self, root: Prefix) -> Self {
        self.root = root;
        self
    }

    /// Returns this verifier reading moq resources under `mount` instead of [`DEFAULT_MOUNT`].
    ///
    /// Two nodes that trust the same principal under different mounts accept
    /// different chains.
    #[must_use]
    pub fn with_mount(mut self, mount: impl Into<String>) -> Self {
        self.mount = mount.into();
        self
    }

    /// Returns this verifier also accepting chains that the peer addressed to `service`.
    ///
    /// Such a chain's last link names `service`, such as this node's own
    /// key, and the peer signed it. The peer can then present a short-lived
    /// link that only this service accepts.
    #[must_use]
    pub fn with_service(mut self, service: VerifyingKey) -> Self {
        self.service = Some(service);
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

    /// Verifies `chain` as presented by `holder`, and returns what it authorizes.
    ///
    /// The holder is the key the chain is bound to, such as the peer of a
    /// session. Any id that borrows as a 32-byte ed25519 public key works, as
    /// iroh's `EndpointId` and `PublicKey` do. A chain that grants nothing
    /// under the verifier's mount and root is a rejection.
    ///
    /// This is [`TokenVerifier::verify`] for a chain that is decoded already,
    /// with the request's peer as the holder, so a caller that picks a
    /// verifier by the chain's [`principal`](Chain::principal) decodes the
    /// token once.
    pub fn verify_chain<H>(&self, chain: &Chain, holder: &H) -> Decision
    where
        H: Borrow<[u8; 32]>,
    {
        let capability = self.check(chain, holder.borrow())?;
        let grant = capability.grant();
        if grant.subscribe.is_empty() && grant.publish.is_empty() {
            return Err(Rejection::new(format!(
                "the capability chain grants no path under the mount {:?}",
                self.mount
            )));
        }
        Ok(Authorization {
            grant,
            expires: chain.expires(),
        })
    }

    /// Verifies `chain` as [`verify_chain`](Self::verify_chain) does, for a pull.
    ///
    /// The authorization's subscribe half holds the paths the holder may have
    /// a node pull a ticket under, where the chain grants `read` and `use`
    /// together, and its publish half is empty. A chain that allows no pull
    /// is a rejection.
    pub fn verify_pull<H>(&self, chain: &Chain, holder: &H) -> Decision
    where
        H: Borrow<[u8; 32]>,
    {
        let capability = self.check(chain, holder.borrow())?;
        if capability.pull.is_empty() {
            return Err(Rejection::new(
                "the capability chain allows no pulls: it grants read and use together on no path",
            ));
        }
        Ok(Authorization {
            grant: Grant {
                subscribe: capability.pull,
                publish: Prefixes::new(),
            },
            expires: chain.expires(),
        })
    }

    /// Checks `chain` as presented by `holder`, and returns its capability under the mount and root.
    fn check(&self, chain: &Chain, holder: &[u8; 32]) -> Result<MoqCapability, Rejection> {
        let peer = VerifyingKey::from_bytes(holder)
            .map_err(|_| Rejection::new("the holder is not an ed25519 key"))?;
        if chain.principal() != self.principal {
            return Err(Rejection::new(
                "another principal issued the capability chain",
            ));
        }
        let invoker = self.invoker(chain, &peer)?;
        let proofs: Vec<&Delegation<ResourceCap>> = chain.links.iter().collect();
        // Every link permits the meet, so this checks the links' expiry, the
        // principal, the owners and the invoker.
        if let Err(err) = Authorizer::new(self.principal).check_invocation_from(
            invoker,
            chain.meet.clone(),
            &proofs,
        ) {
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
        Ok(MoqCapability::from_resource(&chain.meet, &self.mount).within(&self.root))
    }

    /// Returns the key the chain is invoked as when `peer` presents it.
    ///
    /// The last link names the peer, or, with a service, names the service
    /// and was signed by the peer.
    fn invoker(&self, chain: &Chain, peer: &VerifyingKey) -> Result<VerifyingKey, Rejection> {
        let holder = chain.holder();
        if holder == *peer {
            return Ok(holder);
        }
        match self.service {
            Some(service) if holder == service && chain.last_issuer() == *peer => Ok(service),
            _ => Err(Rejection::new(
                "the capability chain is bound to another key than the peer's",
            )),
        }
    }
}

impl<P> TokenVerifier<P> for RcanVerifier
where
    P: PeerId + Borrow<[u8; 32]>,
{
    fn verify(&self, token: &str, request: &PeerRequest<P>) -> Decision {
        self.verify_chain(&token.parse()?, request.peer())
    }
}

/// A capability chain, from the principal that issued it to the key that holds it.
///
/// The first link is the principal's, and each later link delegates on what
/// the chain grants, the same or narrower. A chain is never empty. Decoding
/// checks the shape of the chain and every signature, but not expiry or who
/// presents it: a [`RcanVerifier`] that trusts the principal checks those.
///
/// A peer presents it as a token, from [`to_token`](Self::to_token). The
/// binary form, from [`to_bytes`](Self::to_bytes), is the postcard sequence
/// of the encoded links, as a chain file holds it.
///
/// # Examples
///
/// ```
/// use std::time::{Duration, SystemTime};
///
/// use ed25519_dalek::SigningKey;
/// use moq_ext_access::policy::{Chain, DEFAULT_MOUNT, MoqCapability};
///
/// let team = SigningKey::from_bytes(&[1; 32]);
/// let alice = SigningKey::from_bytes(&[2; 32]);
/// let camera = SigningKey::from_bytes(&[3; 32]);
/// let member = MoqCapability::new().with_subscribe(moq_net::Prefix::all());
/// let in_days = |days: u64| SystemTime::now() + Duration::from_secs(days * 24 * 3600);
/// let to_alice = Chain::issue(&team, alice.verifying_key(), &member, DEFAULT_MOUNT, in_days(30));
/// // Alice hands the same grant on to her camera, for a day.
/// let to_camera = to_alice
///     .delegate(&alice, camera.verifying_key(), in_days(1))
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
    /// Whether the link is an auto-delegation, which forwards what its issuer gets from any principal.
    pub auto: bool,
    /// The link's grants that name moq paths, in the text form, such as `read,write:moq/live/`.
    pub grants: Vec<String>,
    /// The link's grants that name no moq path under the mount, which a moq node ignores.
    pub foreign: Vec<String>,
}

impl Chain {
    /// Returns a chain of one link: `principal` issues `capability` under `mount` to `to`.
    ///
    /// The link is valid through the second of `expires`.
    #[must_use]
    pub fn issue(
        principal: &SigningKey,
        to: VerifyingKey,
        capability: &MoqCapability,
        mount: &str,
        expires: SystemTime,
    ) -> Self {
        let cap = capability.to_resource(mount);
        let link = Delegation::issue(principal, to, &cap, link_expiry(expires));
        Self {
            links: vec![link],
            meet: cap,
        }
    }

    /// Returns this chain with one more link, from its holder to `to`, that passes on the chain's whole grant.
    ///
    /// # Errors
    ///
    /// Fails with [`ChainError::NotHolder`] if `holder` is not the key the
    /// last link names, and with [`ChainError::TooManyLinks`] if the chain
    /// already has [`MAX_LINKS`] links.
    pub fn delegate(
        &self,
        holder: &SigningKey,
        to: VerifyingKey,
        expires: SystemTime,
    ) -> Result<Self, ChainError> {
        self.extend(holder, to, self.meet.clone(), expires)
    }

    /// Returns this chain with one more link, from its holder to `to`, that passes on `capability` under `mount`.
    ///
    /// # Errors
    ///
    /// Fails as [`delegate`](Self::delegate) does, and with
    /// [`ChainError::Wider`] if `capability` grants more than the chain.
    pub fn delegate_narrowed(
        &self,
        holder: &SigningKey,
        to: VerifyingKey,
        capability: &MoqCapability,
        mount: &str,
        expires: SystemTime,
    ) -> Result<Self, ChainError> {
        let cap = capability.to_resource(mount);
        if !self.meet.permits(&cap) {
            return Err(ChainError::Wider);
        }
        self.extend(holder, to, cap, expires)
    }

    /// Returns this chain with a link from `holder` to `to` that carries `cap`.
    fn extend(
        &self,
        holder: &SigningKey,
        to: VerifyingKey,
        cap: ResourceCap,
        expires: SystemTime,
    ) -> Result<Self, ChainError> {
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

    /// Returns the key that signed the last link.
    fn last_issuer(&self) -> VerifyingKey {
        *self.links[self.links.len() - 1].issuer()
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

    /// Reports whether every link of the chain expires.
    #[must_use]
    pub fn every_link_expires(&self) -> bool {
        self.links
            .iter()
            .all(|link| matches!(link.expires(), Expires::At(_)))
    }

    /// Returns what the chain grants on the moq paths under `mount`: the meet of all links.
    #[must_use]
    pub fn capability(&self, mount: &str) -> MoqCapability {
        MoqCapability::from_resource(&self.meet, mount)
    }

    /// Returns each link, with its grants in the text form, for display.
    #[must_use]
    pub fn describe(&self, mount: &str) -> Vec<LinkSummary> {
        self.links
            .iter()
            .map(|link| {
                let (grants, foreign): (Vec<_>, Vec<_>) = link
                    .capability()
                    .spell(mount)
                    .into_iter()
                    .partition(|(_, moq)| *moq);
                LinkSummary {
                    issuer: *link.issuer(),
                    audience: *link.audience(),
                    expires: expiry_time(link.expires()),
                    auto: link.capability_owner().is_none(),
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
    /// The link count, the link sizes, the version of each link, and that
    /// the links follow each other from one principal are checked before any
    /// signature.
    ///
    /// # Errors
    ///
    /// Fails with [`ChainError::Empty`], [`ChainError::TooManyLinks`] or
    /// [`ChainError::TooLarge`] if the chain is outside the limits, with
    /// [`ChainError::Version1`] for a link in rcan's version-1 format, with
    /// [`ChainError::Broken`] if the links do not follow each other, with
    /// [`ChainError::BadSignature`] if a signature does not verify, and with
    /// [`ChainError::Malformed`] if a link or its capability does not decode.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ChainError> {
        let raw = checked_links(bytes)?;
        let mut links = Vec::with_capacity(raw.len());
        for link in raw {
            links.push(Delegation::<ResourceCap>::decode(link).map_err(decode_error)?);
        }
        let meet = links
            .iter()
            .map(Delegation::capability)
            .reduce(|meet, cap| meet.meet(&cap))
            .expect("a chain has a link");
        Ok(Self { links, meet })
    }

    /// Returns the key that issued the first link of `token`, before checking any signature.
    ///
    /// It checks what [`from_bytes`](Self::from_bytes) checks before the
    /// signatures, so a verifier can refuse a chain from a principal it does
    /// not trust without verifying one.
    ///
    /// # Errors
    ///
    /// Fails as [`FromStr`] does, except for the signature and capability checks.
    pub fn peek_principal(token: &str) -> Result<VerifyingKey, ChainError> {
        let bytes = token_bytes(token)?;
        let raw = checked_links(&bytes)?;
        VerifyingKey::from_bytes(&header(raw[0])?.issuer)
            .map_err(|_| ChainError::malformed("the first issuer is not an ed25519 key"))
    }

    /// Reports whether `token` has the form of a chain, without decoding it.
    ///
    /// A token that starts with `rcan2:` is a chain, and so is one with
    /// `rcan1:`, which decoding refuses as [`ChainError::Version1`].
    #[must_use]
    pub fn is_chain(token: &str) -> bool {
        token.starts_with(CHAIN_PREFIX) || token.starts_with(V1_PREFIX)
    }
}

impl fmt::Debug for Chain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let grants: Vec<String> = self
            .meet
            .spell(DEFAULT_MOUNT)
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

impl FromStr for Chain {
    type Err = ChainError;

    /// Decodes a token from [`to_token`](Chain::to_token), within the size limits.
    ///
    /// The token's base32 may be in either case. See
    /// [`from_bytes`](Chain::from_bytes) for what decoding checks.
    fn from_str(token: &str) -> Result<Self, Self::Err> {
        Self::from_bytes(&token_bytes(token)?)
    }
}

/// Returns the binary form of a chain token, within the size limits.
fn token_bytes(token: &str) -> Result<Vec<u8>, ChainError> {
    if token.starts_with(V1_PREFIX) {
        return Err(ChainError::Version1);
    }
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

/// The fields of a link's header, read at their fixed offsets before its signature is checked.
struct Header {
    issuer: [u8; 32],
    audience: [u8; 32],
    /// The capability's owner: the issuer, the named root, or `None` for an auto-delegation.
    owner: Option<[u8; 32]>,
}

/// Splits the binary form of a chain into its links, and checks their shape before any signature.
///
/// Refuses more than [`MAX_LINKS`] links before reading one, a link over
/// [`MAX_LINK_BYTES`], trailing bytes, a link in another format version, and
/// links that do not follow each other from the first issuer.
fn checked_links(bytes: &[u8]) -> Result<Vec<&[u8]>, ChainError> {
    let mut rest = bytes;
    let count = take_varint(&mut rest)?;
    if count == 0 {
        return Err(ChainError::Empty);
    }
    if count > MAX_LINKS as u64 {
        return Err(ChainError::TooManyLinks {
            links: usize::try_from(count).unwrap_or(usize::MAX),
        });
    }
    let mut links = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let len = take_varint(&mut rest)?;
        if len > MAX_LINK_BYTES as u64 {
            return Err(ChainError::TooLarge);
        }
        let (link, after) = rest
            .split_at_checked(len as usize)
            .ok_or_else(|| ChainError::malformed("the chain is truncated"))?;
        links.push(link);
        rest = after;
    }
    if !rest.is_empty() {
        return Err(ChainError::malformed("trailing bytes after the last link"));
    }
    let headers = links
        .iter()
        .map(|link| header(link))
        .collect::<Result<Vec<_>, _>>()?;
    let principal = headers[0].issuer;
    for (nth, header) in headers.iter().enumerate() {
        let follows = nth == 0 || header.issuer == headers[nth - 1].audience;
        let owned = header.owner.is_none_or(|owner| owner == principal);
        if !follows || !owned {
            return Err(ChainError::Broken);
        }
    }
    Ok(links)
}

/// Reads the header of one encoded link at its fixed offsets.
///
/// The layout is `0x02 || issuer[32] || audience[32] || origin`, where the
/// origin is `0` for the issuer's own capability, `1` and the owner's key for
/// a delegation, and `2` for an auto-delegation.
fn header(link: &[u8]) -> Result<Header, ChainError> {
    let truncated = || ChainError::malformed("a link is truncated");
    match link.first() {
        Some(0x02) => {}
        Some(0x01 | 0x20) => return Err(ChainError::Version1),
        Some(version) => {
            return Err(ChainError::malformed(format!(
                "unknown link version {version:#x}"
            )));
        }
        None => return Err(truncated()),
    }
    let key = |at: usize| -> Result<[u8; 32], ChainError> {
        link.get(at..at + 32)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(truncated)
    };
    let issuer = key(1)?;
    let audience = key(33)?;
    // The origin tags are single-byte varints.
    let owner = match link.get(65) {
        Some(0) => Some(issuer),
        Some(1) => Some(key(66)?),
        Some(2) => None,
        Some(tag) => {
            return Err(ChainError::malformed(format!(
                "unknown capability origin {tag}"
            )));
        }
        None => return Err(truncated()),
    };
    Ok(Header {
        issuer,
        audience,
        owner,
    })
}

/// Takes one canonical postcard varint from the front of `buf`.
fn take_varint(buf: &mut &[u8]) -> Result<u64, ChainError> {
    let (value, rest) = postcard::take_from_bytes::<u64>(buf)
        .map_err(|err| ChainError::malformed(format!("invalid varint: {err}")))?;
    let consumed = &buf[..buf.len() - rest.len()];
    let canonical = postcard::to_stdvec(&value).expect("a u64 encodes");
    if consumed != canonical.as_slice() {
        return Err(ChainError::malformed(
            "a varint is not in its shortest form",
        ));
    }
    *buf = rest;
    Ok(value)
}

/// Maps rcan's error from decoding one link.
fn decode_error(err: DecodeError) -> ChainError {
    match err {
        DecodeError::UnsupportedV1 { .. } => ChainError::Version1,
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
///
/// A time beyond the clock's range is never.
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
