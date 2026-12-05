//! Access control for moq nodes, independent of the transport.
//!
//! - [`Grant`]: what a session may subscribe to and publish.
//! - [`SessionRequest`]: what a peer asked for when it opened a session.
//! - [`Direction`]: which side opened a session.
//! - [`Audience`]: who may see a publication, generic over the peer id.
//! - [`PeerGroupId`]: names a peer group, a member list on a path root.
//! - [`AudienceKind`]: an [`Audience`] as a registry keeps it, the current set.
//! - [`visible_paths`]: the paths a link may see, given its [`Viewer`].
//! - [`policy`]: who may hold a session, and with which [`Grant`].
//! - [`PathOwnership`]: a rule for which peer owns a path, and which paths each
//!   peer owns.
//!
//! The default build carries no JWT or crypto stack. The `jwt` feature adds
//! `policy::JwtVerifier` on moq-auth, and the `rcan` feature adds
//! `policy::RcanVerifier` on ed25519 capability chains in rcan's delegation
//! format version 2. No `rcan` type is part of the public API, so a release of
//! `rcan` with the same format is no breaking change here. A conversion between
//! [`Grant`] and `moq_auth::Grant` is left out on purpose: expiry lives on
//! [`policy::Authorization`], not on the grant.

#![forbid(unsafe_code)]

use std::{
    collections::BTreeSet,
    fmt::{self, Debug, Display},
    hash::Hash,
    sync::Arc,
};

use moq_net::{Prefix, Prefixes};
use n0_error::stack_error;

pub mod policy;

/// An error returned when a path is not a valid grant prefix.
#[stack_error(derive)]
#[error("{path:?} is not a valid grant prefix")]
pub struct InvalidPath {
    /// The path that was given.
    pub path: String,
    #[error(source, std_err)]
    source: moq_net::InvalidPrefix,
}

/// A peer's identity: any small, comparable, printable id.
pub trait PeerId: Clone + Eq + Ord + Hash + Debug + Display + Send + Sync + 'static {}

impl<T: Clone + Eq + Ord + Hash + Debug + Display + Send + Sync + 'static> PeerId for T {}

/// What a session may subscribe to from a node, and publish into it.
///
/// The shape of a moq-auth grant, so a token means the same thing to a node
/// and to a media relay. Each member is a path prefix that covers the path and
/// every path beneath it; the empty prefix covers everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grant {
    /// The paths the peer may subscribe to.
    pub subscribe: Prefixes,
    /// The paths the peer may publish into the node's route table.
    pub publish: Prefixes,
}

impl Grant {
    /// Returns a grant that allows everything in both directions.
    #[must_use]
    pub fn everything() -> Self {
        Self {
            subscribe: Prefixes::all(),
            publish: Prefixes::all(),
        }
    }

    /// Returns a grant to subscribe to everything and publish nothing.
    #[must_use]
    pub fn subscribe_only() -> Self {
        Self {
            subscribe: Prefixes::all(),
            publish: Prefixes::new(),
        }
    }

    /// Returns a grant to subscribe to everything and publish only at `publish`.
    ///
    /// With a prefix that names the peer, such as `live/<peer id>`, no peer
    /// can publish at another's paths.
    #[must_use]
    pub fn publish_under(publish: impl Into<Prefixes>) -> Self {
        Self {
            subscribe: Prefixes::all(),
            publish: publish.into(),
        }
    }

    /// Returns a grant that allows nothing in either direction.
    #[must_use]
    pub fn nothing() -> Self {
        Self {
            subscribe: Prefixes::new(),
            publish: Prefixes::new(),
        }
    }

    /// Returns this grant with the prefix `text` added to what the peer may
    /// publish: the path it names and every path beneath it.
    ///
    /// # Errors
    ///
    /// Fails with [`InvalidPath`] if `text` is not a valid prefix: it holds
    /// `*`, has an empty segment, or has too many segments.
    pub fn with_publish_prefix(mut self, text: &str) -> Result<Self, InvalidPath> {
        let prefix = text.parse::<Prefix>().map_err(|source| InvalidPath {
            path: text.to_owned(),
            source,
        })?;
        self.publish.insert(prefix);
        Ok(self)
    }

    /// Returns a grant that allows what either this grant or `other` allows.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let mut union = self.clone();
        union.subscribe.extend(other.subscribe.iter().cloned());
        union.publish.extend(other.publish.iter().cloned());
        union
    }

    /// Reports whether the peer may subscribe to `path`.
    #[must_use]
    pub fn allows_subscribe(&self, path: &str) -> bool {
        self.subscribe.matches(path)
    }

    /// Reports whether the peer may publish `path`.
    #[must_use]
    pub fn allows_publish(&self, path: &str) -> bool {
        self.publish.matches(path)
    }
}

/// The wire convention for the token a dialing peer presents.
///
/// The SETUP of moq-lite-06 and older has no token field, so a token also
/// rides the `jwt` query of the setup path.
pub mod token {
    use moq_net::setup::Token;

    /// The prefix of an rcan capability chain's token, before the base32 of its binary form.
    ///
    /// It is named after rcan's format version 2. A ticket can so store a
    /// chain in its binary form without the `rcan` feature.
    pub const RCAN_CHAIN_PREFIX: &str = "rcan2:";

    /// The most bytes the binary form of an rcan chain may take.
    ///
    /// Eight links of at most 2 KiB each, the `rcan` feature's `MAX_LINKS`
    /// and `MAX_LINK_BYTES`, each with its postcard length.
    pub const MAX_CHAIN_BYTES: usize = 1 + 8 * (2 + 2 * 1024);

    /// Returns the token form of an rcan chain's binary form: [`RCAN_CHAIN_PREFIX`] and its lowercase, unpadded base32.
    #[must_use]
    pub fn chain_token(bytes: &[u8]) -> String {
        let encoded = data_encoding::BASE32_NOPAD
            .encode(bytes)
            .to_ascii_lowercase();
        format!("{RCAN_CHAIN_PREFIX}{encoded}")
    }

    /// Returns the binary form an rcan chain token spells, in either case, or `None` for a token that is no chain.
    #[must_use]
    pub fn chain_bytes(token: &str) -> Option<Vec<u8>> {
        let encoded = token.strip_prefix(RCAN_CHAIN_PREFIX)?;
        data_encoding::BASE32_NOPAD_NOCASE
            .decode(encoded.as_bytes())
            .ok()
    }

    /// Returns `token` as the MoQ SETUP carries it.
    #[must_use]
    pub fn setup_token(token: &str) -> Token {
        Token {
            kind: Token::OUT_OF_BAND,
            value: token.as_bytes().to_vec(),
        }
    }

    /// Returns the setup target for `path`, with `token` in its `jwt` query.
    ///
    /// `path` is a URL path, without its query. Escapes it already holds stay
    /// as they are. Characters a URL path cannot hold, such as a space or
    /// `?`, are percent-encoded.
    #[must_use]
    pub fn setup_url(path: &str, token: Option<&str>) -> String {
        let mut url = url::Url::parse("moqt://setup/").expect("a valid URL");
        url.set_path(&format!("/{}", path.trim_start_matches('/')));
        if let Some(token) = token {
            url.query_pairs_mut().append_pair("jwt", token);
        }
        match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        }
    }
}

/// What a peer asked for when it opened a session.
///
/// Its `Debug` output names the query keys and whether a credential is
/// present, but never a query value or the token, so a request is safe to log.
#[derive(Clone, Default)]
pub struct SessionRequest {
    path: String,
    query: Vec<(String, String)>,
    credential: Credential,
}

/// The credential a peer presented outside the request target.
#[derive(Clone, Default)]
enum Credential {
    /// None: the token is the one in the query, if any.
    #[default]
    InQuery,
    /// A token, such as the out-of-band token of a MoQ SETUP.
    Token(String),
    /// A credential no verifier can read: of another kind, not UTF-8, or one of two different tokens.
    Unusable,
}

impl fmt::Debug for SessionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Vec<&str> = self.query.iter().map(|(key, _)| key.as_str()).collect();
        f.debug_struct("SessionRequest")
            .field("path", &self.path)
            .field("query_keys", &keys)
            .field("token", &self.presents_credential().then_some("<redacted>"))
            .finish()
    }
}

impl SessionRequest {
    /// Parses a request target, `/<path>?<query>`.
    #[must_use]
    pub fn new(target: &str) -> Self {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let query = url::form_urlencoded::parse(query.as_bytes())
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let mut request = Self {
            path: path.trim_matches('/').to_owned(),
            query,
            credential: Credential::InQuery,
        };
        if request.query_tokens().nth(1).is_some() {
            request.credential = Credential::Unusable;
        }
        request
    }

    /// Returns the distinct tokens of the query: its `jwt` and `token` values.
    fn query_tokens(&self) -> impl Iterator<Item = &str> {
        let mut seen = Vec::new();
        self.query
            .iter()
            .filter(|(key, _)| key == "jwt" || key == "token")
            .map(|(_, value)| value.as_str())
            .filter(move |value| {
                let new = !seen.contains(value);
                if new {
                    seen.push(*value);
                }
                new
            })
    }

    /// Returns what a client asked for in its MoQ SETUP: a path, and maybe a token.
    #[must_use]
    pub fn from_handshake(handshake: &moq_net::server::Handshake) -> Self {
        let token = handshake
            .token()
            .map(|token| (token.kind, token.value.as_slice()));
        Self::from_setup(handshake.path(), token)
    }

    /// Returns the request of a SETUP with `target` and a token of the given type and bytes.
    ///
    /// An out-of-band token, type [`moq_net::setup::Token::OUT_OF_BAND`],
    /// that is valid UTF-8 is the request's token. Any other token is
    /// unusable: the request then has no [`token`](Self::token), not even one
    /// from the query, but still [presents a credential](Self::presents_credential),
    /// so a policy can refuse it rather than take the peer for anonymous. So
    /// is a token that differs from one in the query, and two different
    /// tokens in the query: a session presents one token.
    #[must_use]
    pub fn from_setup(target: &str, token: Option<(u64, &[u8])>) -> Self {
        let mut request = Self::new(target);
        if let Some((kind, value)) = token {
            request.credential = match std::str::from_utf8(value) {
                Ok(token)
                    if kind == moq_net::setup::Token::OUT_OF_BAND
                        && matches!(request.credential, Credential::InQuery)
                        && request.query_tokens().all(|queried| queried == token) =>
                {
                    Credential::Token(token.to_owned())
                }
                _ => Credential::Unusable,
            };
        }
        request
    }

    /// Sets the token the peer presented outside the target, such as in its MoQ SETUP.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.credential = Credential::Token(token.into());
        self
    }

    /// Returns this request for `path`, with the same query and credential.
    ///
    /// `path` is a path as it is, not a request target: a `?` in it is part
    /// of the path, never the start of a query whose token the request would
    /// then present.
    #[must_use]
    pub fn with_path(mut self, path: &str) -> Self {
        path.trim_matches('/').clone_into(&mut self.path);
        self
    }

    /// Returns the request path, without its query.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns a query parameter of the request, such as `jwt`.
    #[must_use]
    pub fn query(&self, key: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// Reports whether the peer dialed as a forwarder, with [`FORWARDER_ROLE`] in its SETUP path.
    ///
    /// A forwarder carries what it reads on to other peers, so a node offers
    /// it less than a plain session: see [`Viewer::Forwarder`].
    #[must_use]
    pub fn is_forwarder(&self) -> bool {
        self.query(FORWARDER_ROLE.0) == Some(FORWARDER_ROLE.1)
    }

    /// Returns the token the peer presented.
    ///
    /// That is the token set with [`with_token`](Self::with_token), or else the
    /// `jwt` query parameter, or else the `token` one. Writers use `jwt`, which
    /// moq-relay reads. A request whose SETUP token is unusable has none: see
    /// [`presents_credential`](Self::presents_credential).
    #[must_use]
    pub fn token(&self) -> Option<&str> {
        match &self.credential {
            Credential::Token(token) => Some(token),
            Credential::Unusable => None,
            Credential::InQuery => self.query("jwt").or_else(|| self.query("token")),
        }
    }

    /// Reports whether the peer presented a credential, usable or not.
    ///
    /// It is true when the request has a [`token`](Self::token), and also
    /// when its SETUP carried a token of another kind or one that is not
    /// UTF-8. A peer for which this is false is anonymous.
    #[must_use]
    pub fn presents_credential(&self) -> bool {
        matches!(self.credential, Credential::Unusable) || self.token().is_some()
    }
}

/// The SETUP path query, key and value, that marks a session its dialer opens as a forwarder.
///
/// An older peer never sends it, and so opens a plain session. A media
/// relay that pulls a broadcast sends it too, since it serves what it reads
/// to everyone it admits.
pub const FORWARDER_ROLE: (&str, &str) = ("role", "forwarder");

/// Names a peer group: a member list bound to a path root.
///
/// The node that owns the peer group derives the id. This crate only
/// compares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PeerGroupId([u8; 32]);

impl PeerGroupId {
    /// Returns the peer group id with these bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the bytes of the id.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Who may see a publication.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Audience<P: PeerId> {
    /// Every session whose grant covers the path, media relays included.
    Granted,
    /// These peers, as the set changes.
    ///
    /// Never offered to media relays. The publication holds the set: change it
    /// through a clone of the watchable.
    ///
    /// Never offered to a forwarder either, so a relay that pulls as a
    /// forwarder never reads it. Still, do not put a relay's endpoint id in
    /// the set: a relay that dials the publisher as an ordinary peer reads
    /// the publication, and then serves it to every session its own policy
    /// admits.
    Peers(n0_watcher::Watchable<BTreeSet<P>>),
    /// The members of the peer group with this id, as the node's registry holds them.
    ///
    /// The registry, not the publication, holds the member list, so the
    /// audience always matches the peer group. Offered to a member, and to a
    /// member that dials as a forwarder for the peer group. Never offered to
    /// a media relay.
    PeerGroup(PeerGroupId),
}

impl<P: PeerId> Audience<P> {
    /// Returns an audience of `peers`, as a set nobody else holds.
    ///
    /// ```
    /// use moq_ext_access::Audience;
    ///
    /// let only_bob: Audience<&str> = Audience::peers(["bob"]);
    /// ```
    #[must_use]
    pub fn peers(peers: impl IntoIterator<Item = P>) -> Self {
        Self::Peers(n0_watcher::Watchable::new(peers.into_iter().collect()))
    }
}

#[allow(
    clippy::derivable_impls,
    reason = "a derived Default would require `P: Default`, which peer ids such as iroh's EndpointId are not"
)]
impl<P: PeerId> Default for Audience<P> {
    fn default() -> Self {
        Self::Granted
    }
}

/// An [`Audience`] as a registry keeps it: the current set, not its watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudienceKind<P: PeerId> {
    /// See [`Audience::Granted`].
    Granted,
    /// See [`Audience::Peers`], as of now.
    Peers(BTreeSet<P>),
    /// See [`Audience::PeerGroup`], with the member list as of now.
    PeerGroup(PeerGroupId, BTreeSet<P>),
}

impl<P: PeerId> AudienceKind<P> {
    /// Returns `audience` as of now, with `members` naming a peer group's members.
    ///
    /// `members` is called only for an [`Audience::PeerGroup`], with its id.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::collections::BTreeSet;
    ///
    /// use moq_ext_access::{Audience, AudienceKind};
    ///
    /// let audience: Audience<&str> = Audience::peers(["bob"]);
    /// let kind = AudienceKind::of(&audience, |_| BTreeSet::new());
    /// assert_eq!(kind, AudienceKind::Peers(BTreeSet::from(["bob"])));
    /// ```
    pub fn of(audience: &Audience<P>, members: impl FnOnce(&PeerGroupId) -> BTreeSet<P>) -> Self {
        match audience {
            Audience::Granted => Self::Granted,
            Audience::Peers(peers) => Self::Peers(peers.get()),
            Audience::PeerGroup(id) => Self::PeerGroup(*id, members(id)),
        }
    }
}

/// Which side opened a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// The peer dialed this node.
    Accepted,
    /// This node dialed the peer.
    Dialed,
}

/// What kind of link a session or a media relay attachment is.
///
/// The kind decides which publications a link may be offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LinkKind {
    /// A session with a peer, dialed or accepted.
    Direct,
    /// A media relay, which gets the [`Audience::Granted`] publications.
    Relay,
}

/// The link that [`visible_paths`] works out the visible publications for.
#[derive(Debug)]
#[non_exhaustive]
pub enum Viewer<'a, P: PeerId> {
    /// A session with this peer, dialed or accepted.
    Direct(&'a P),
    /// A media relay, which gets the [`Audience::Granted`] publications.
    Relay,
    /// A session that `peer` dialed to forward what it reads to others.
    ///
    /// Sees `Granted` publications, and those of the `peer_groups` that list
    /// the peer. Never sees a `Peers` one.
    Forwarder {
        /// The peer that dialed the session.
        peer: &'a P,
        /// The peer groups the peer may forward for.
        peer_groups: &'a BTreeSet<PeerGroupId>,
    },
}

/// A rule for which peer owns a path, and which paths each peer owns.
///
/// The two halves agree: [`owner_of`](Self::owner_of) a path that
/// [`owned_paths`](Self::owned_paths) gives a peer names that peer or no one.
///
/// Ownership must carry down to sub-paths: every path beneath a path a peer
/// owns is owned by that peer or by no one. A grant is a set of prefixes,
/// so a peer that may publish at a path it owns, such as through a ticket
/// claim, may publish beneath it too. A rule whose owner is a later
/// segment, such as `<name>/<peer>`, breaks this: a claim on `cam/<bob>`
/// would let Bob publish `cam/<bob>/<carol>`, which names Carol.
///
/// A rule governs the paths of its [`domain`](Self::domain). Inside them, a
/// path belongs to the peer [`owner_of`](Self::owner_of) names or to no
/// one, and the paths a peer owns lie inside them. Outside them the rule
/// says nothing, and other rules decide.
///
/// A pair `(A, B)` is the union of two rules.
pub trait PathOwnership<P: PeerId>: Debug + Send + Sync + 'static {
    /// Returns the prefixes this rule governs.
    fn domain(&self) -> Prefixes;

    /// Returns the prefixes of the paths `peer` owns, all inside the [`domain`](Self::domain).
    fn owned_paths(&self, peer: &P) -> Prefixes;

    /// Returns the peer that owns `path`, or `None` for a path no peer owns or outside this rule.
    fn owner_of(&self, path: &str) -> Option<P>;
}

impl<P: PeerId, T: PathOwnership<P> + ?Sized> PathOwnership<P> for Arc<T> {
    fn domain(&self) -> Prefixes {
        (**self).domain()
    }

    fn owned_paths(&self, peer: &P) -> Prefixes {
        (**self).owned_paths(peer)
    }

    fn owner_of(&self, path: &str) -> Option<P> {
        (**self).owner_of(path)
    }
}

impl<P: PeerId, A: PathOwnership<P>, B: PathOwnership<P>> PathOwnership<P> for (A, B) {
    fn domain(&self) -> Prefixes {
        let mut domain = self.0.domain();
        domain.extend(self.1.domain().iter().cloned());
        domain
    }

    fn owned_paths(&self, peer: &P) -> Prefixes {
        let mut owned = self.0.owned_paths(peer);
        owned.extend(self.1.owned_paths(peer).iter().cloned());
        owned
    }

    fn owner_of(&self, path: &str) -> Option<P> {
        self.0.owner_of(path).or_else(|| self.1.owner_of(path))
    }
}

/// A rule for an area that no peer owns, such as paths a service keeps for itself.
///
/// Its domain is the prefix. Nobody owns a path in it, so no ticket claim,
/// own-path grant or public prefix reaches it through this rule.
///
/// # Examples
///
/// ```
/// use moq_ext_access::{PathOwnership, Reserved};
///
/// let rooms = Reserved("rooms".parse()?);
/// assert!(PathOwnership::<String>::domain(&rooms).matches("rooms/a/b"));
/// assert_eq!(PathOwnership::<String>::owner_of(&rooms, "rooms/a/b"), None);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reserved(pub Prefix);

impl<P: PeerId> PathOwnership<P> for Reserved {
    fn domain(&self) -> Prefixes {
        Prefixes::from(self.0.clone())
    }

    fn owned_paths(&self, _peer: &P) -> Prefixes {
        Prefixes::new()
    }

    fn owner_of(&self, _path: &str) -> Option<P> {
        None
    }
}

/// Returns the paths of `publications` that `viewer` may see, as prefixes.
///
/// A publication is visible when the link's `grant` covers its path and its
/// audience admits the link. A media relay sees `Granted` publications, and
/// never a `Peers` or `PeerGroup` one, which it would forward to anyone. A
/// direct link is in a `Peers` or `PeerGroup` audience when its peer is in the
/// set. A forwarder sees a `PeerGroup` publication when it may forward for the
/// peer group and is a member, and never a `Peers` one.
///
/// A moq grant is a set of prefixes, each covering its whole subtree, so a
/// visible publication with a hidden one beneath it is left out too: listing
/// it would expose the hidden one. A path that is not a valid prefix is left
/// out as well.
///
/// moq bounds the result: it refuses an AUTH_OK larger than 64 KiB. A link
/// that may see publications whose paths add up to more bytes cannot be
/// granted them one by one.
#[must_use]
pub fn visible_paths<'a, P: PeerId>(
    publications: impl IntoIterator<Item = (&'a str, &'a AudienceKind<P>)>,
    grant: &Grant,
    viewer: Viewer<'_, P>,
) -> Prefixes {
    let (shown, hidden): (Vec<_>, Vec<_>) = publications
        .into_iter()
        .partition(|(path, audience)| visible(path, audience, grant, &viewer));
    shown
        .into_iter()
        .filter_map(|(path, _)| path.parse::<Prefix>().ok())
        .filter(|prefix| !hidden.iter().any(|(path, _)| prefix.matches(path)))
        .collect()
}

/// Reports whether a publication at `path` for `audience` belongs on a link.
fn visible<P: PeerId>(
    path: &str,
    audience: &AudienceKind<P>,
    grant: &Grant,
    viewer: &Viewer<'_, P>,
) -> bool {
    if !grant.allows_subscribe(path) {
        return false;
    }
    match (audience, viewer) {
        (AudienceKind::Granted, _) => true,
        (AudienceKind::Peers(peers) | AudienceKind::PeerGroup(_, peers), Viewer::Direct(peer)) => {
            peers.contains(*peer)
        }
        (AudienceKind::PeerGroup(id, members), Viewer::Forwarder { peer, peer_groups }) => {
            peer_groups.contains(id) && members.contains(*peer)
        }
        (AudienceKind::Peers(_), Viewer::Forwarder { .. })
        | (AudienceKind::Peers(_) | AudienceKind::PeerGroup(..), Viewer::Relay) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rule that gives each peer `<root>/<peer>`.
    #[derive(Debug)]
    struct Under(&'static str);

    impl PathOwnership<String> for Under {
        fn domain(&self) -> Prefixes {
            Prefixes::from(self.0.parse::<Prefix>().expect("prefix"))
        }

        fn owned_paths(&self, peer: &String) -> Prefixes {
            Prefixes::from(
                format!("{}/{peer}", self.0)
                    .parse::<Prefix>()
                    .expect("prefix"),
            )
        }

        fn owner_of(&self, path: &str) -> Option<String> {
            let rest = path.strip_prefix(self.0)?.strip_prefix('/')?;
            let (peer, name) = rest.split_once('/')?;
            (!name.is_empty()).then(|| peer.to_owned())
        }
    }

    #[test]
    fn a_pair_of_rules_is_their_union() {
        let both = (Under("live"), Arc::new(Under("rooms")));
        let bob = "bob".to_owned();
        let scope = both.owned_paths(&bob);
        assert!(scope.matches("live/bob/cam"));
        assert!(scope.matches("rooms/bob/cam"));
        assert!(!scope.matches("live/carol/cam"));
        assert_eq!(both.owner_of("live/bob/cam"), Some(bob.clone()));
        assert_eq!(both.owner_of("rooms/bob/cam"), Some(bob));
        assert_eq!(both.owner_of("other/bob/cam"), None);
    }

    /// Returns what `policy` grants `peer` when it connects.
    fn decided(policy: &impl policy::Policy<String>, peer: &str) -> Grant {
        let request = policy::PeerRequest::new(
            peer.to_owned(),
            SessionRequest::default(),
            policy::Event::Connect,
        );
        n0_future::future::block_on(policy.decide(&request))
            .expect("admitted")
            .grant
    }

    #[test]
    fn publish_own_paths_grants_each_peer_its_own_paths() {
        let bob = "bob".to_owned();
        let grant = decided(&policy::PublishOwnPaths(Under("live")), &bob);
        assert!(grant.allows_publish("live/bob/cam"));
        assert!(!grant.allows_publish("live/carol/cam"));
        assert!(grant.allows_subscribe("anything"));
        let both = decided(
            &policy::PublishOwnPaths((Under("live"), Reserved("rooms".parse().expect("prefix")))),
            &bob,
        );
        assert!(both.allows_publish("live/bob/cam"));
        assert!(!both.allows_publish("rooms/bob/cam"));
    }

    #[test]
    fn a_pairs_domain_is_the_union_and_a_reserved_area_has_no_owner() {
        let both = (Under("live"), Reserved("rooms".parse().expect("prefix")));
        let domain = both.domain();
        assert!(domain.matches("live/x") && domain.matches("rooms/x"));
        assert!(!domain.matches("other/x"));
        assert_eq!(both.owner_of("rooms/bob/cam"), None);
        assert!(!both.owned_paths(&"bob".to_owned()).matches("rooms/bob/cam"));
    }

    #[test]
    fn a_request_splits_its_path_and_query() {
        let request = SessionRequest::new("/studio?jwt=abc%2Bdef&x=1");
        assert_eq!(request.path(), "studio");
        assert_eq!(request.query("jwt"), Some("abc+def"));
        assert_eq!(request.query("x"), Some("1"));
        assert_eq!(request.query("y"), None);
    }

    #[test]
    fn the_forwarder_role_rides_the_setup_path() {
        assert!(SessionRequest::new("/?role=forwarder").is_forwarder());
        assert!(SessionRequest::new("/studio?jwt=t&role=forwarder").is_forwarder());
        assert!(!SessionRequest::new("/studio?role=viewer").is_forwarder());
        assert!(!SessionRequest::new("/studio").is_forwarder());
    }

    #[test]
    fn a_setup_token_wins_over_the_query() {
        let request = SessionRequest::new("/studio?jwt=from-query");
        assert_eq!(request.token(), Some("from-query"));
        let request = request.with_token("from-setup");
        assert_eq!(request.token(), Some("from-setup"));
        assert_eq!(SessionRequest::new("/studio").token(), None);
    }

    #[test]
    fn a_token_rides_the_setup_path() {
        let target = token::setup_url("", Some("a+b"));
        assert_eq!(target, "/?jwt=a%2Bb");
        assert_eq!(SessionRequest::new(&target).token(), Some("a+b"));
        assert_eq!(token::setup_token("a+b").value, b"a+b");
    }

    #[test]
    fn a_setup_url_joins_path_and_token() {
        assert_eq!(token::setup_url("", None), "/");
        assert_eq!(token::setup_url("studio/cam", None), "/studio/cam");
        assert_eq!(token::setup_url("/studio", None), "/studio");
        assert_eq!(token::setup_url("studio", Some("abc")), "/studio?jwt=abc");
        let request = SessionRequest::new(&token::setup_url("studio", Some("abc")));
        assert_eq!(request.path(), "studio");
        assert_eq!(request.token(), Some("abc"));
    }

    #[test]
    fn a_setup_url_encodes_what_a_path_cannot_hold() {
        assert_eq!(token::setup_url("my cam?x#y", None), "/my%20cam%3Fx%23y");
        // An escape the path already holds is not encoded twice.
        assert_eq!(token::setup_url("my%20cam", None), "/my%20cam");
    }

    #[test]
    fn grants_match_prefixes() {
        let everything = Grant::everything();
        assert!(everything.allows_subscribe("live/x/cam"));
        assert!(everything.allows_publish("anything"));
        let only = Grant::subscribe_only();
        assert!(only.allows_subscribe("anything"));
        assert!(!only.allows_publish("anything"));
        let live: Prefix = "live".parse().expect("prefix");
        let scoped = Grant {
            subscribe: Prefixes::from(live),
            publish: Prefixes::new(),
        };
        assert!(scoped.allows_subscribe("live/x/cam"));
        assert!(!scoped.allows_subscribe("rooms/t/x/cam"));
        assert!(!scoped.allows_publish("live/x/cam"));
    }

    #[test]
    fn a_publish_prefix_that_is_not_valid_is_an_error() {
        for path in ["a/*/b", "a/**", "a/b*c", "a//b", "/a"] {
            let err = Grant::nothing()
                .with_publish_prefix(path)
                .expect_err("a path with a wildcard");
            assert_eq!(err.path, path);
        }
    }

    #[test]
    fn nothing_and_union_compose() {
        let nothing = Grant::nothing();
        assert!(!nothing.allows_publish("a/b") && !nothing.allows_subscribe("a/b"));
        let one = Grant::nothing()
            .with_publish_prefix("a/b")
            .expect("a literal path");
        assert!(one.allows_publish("a/b") && one.allows_publish("a/b/c"));
        assert!(!one.allows_publish("a/bc") && !one.allows_publish("a"));
        let both = Grant::subscribe_only().union(&one);
        assert!(both.allows_publish("a/b") && both.allows_subscribe("x"));
        assert!(!both.allows_publish("x"));
    }

    #[test]
    fn visibility_follows_grant_audience_and_link() {
        let grant = Grant::everything();
        let granted = AudienceKind::<String>::Granted;
        let peers = AudienceKind::Peers(BTreeSet::from(["a".to_string()]));
        let a = "a".to_string();
        let b = "b".to_string();
        assert!(visible("p", &granted, &grant, &Viewer::Direct(&b)));
        assert!(visible("p", &peers, &grant, &Viewer::Direct(&a)));
        assert!(!visible("p", &peers, &grant, &Viewer::Direct(&b)));
        assert!(visible("p", &granted, &grant, &Viewer::Relay));
        assert!(!visible("p", &peers, &grant, &Viewer::Relay));
        let none = Grant::nothing();
        assert!(!visible("p", &granted, &none, &Viewer::Direct(&a)));
    }

    /// Returns a group with id byte `n` whose members are `members`.
    fn group(n: u8, members: &[&str]) -> AudienceKind<String> {
        AudienceKind::PeerGroup(
            PeerGroupId::from_bytes([n; 32]),
            members.iter().map(|member| member.to_string()).collect(),
        )
    }

    #[test]
    fn a_group_publication_is_visible_to_its_members() {
        let grant = Grant::everything();
        let audience = group(1, &["a"]);
        let (a, b) = ("a".to_string(), "b".to_string());
        assert!(visible("p", &audience, &grant, &Viewer::Direct(&a)));
        assert!(!visible("p", &audience, &grant, &Viewer::Direct(&b)));
    }

    #[test]
    fn a_group_publication_is_visible_to_a_member_forwarding_for_the_group() {
        let grant = Grant::everything();
        let audience = group(1, &["a"]);
        let a = "a".to_string();
        let groups = BTreeSet::from([PeerGroupId::from_bytes([1; 32])]);
        let forwarder = Viewer::Forwarder {
            peer: &a,
            peer_groups: &groups,
        };
        assert!(visible("p", &audience, &grant, &forwarder));
    }

    #[test]
    fn a_group_publication_is_hidden_from_a_forwarder_without_the_group() {
        let grant = Grant::everything();
        let audience = group(1, &["a"]);
        let a = "a".to_string();
        let other = BTreeSet::from([PeerGroupId::from_bytes([2; 32])]);
        let forwarder = Viewer::Forwarder {
            peer: &a,
            peer_groups: &other,
        };
        assert!(!visible("p", &audience, &grant, &forwarder));
        let none = BTreeSet::new();
        let forwarder = Viewer::Forwarder {
            peer: &a,
            peer_groups: &none,
        };
        assert!(!visible("p", &audience, &grant, &forwarder));
    }

    #[test]
    fn a_group_publication_is_hidden_from_a_forwarder_outside_the_group() {
        let grant = Grant::everything();
        let audience = group(1, &["a"]);
        let b = "b".to_string();
        let groups = BTreeSet::from([PeerGroupId::from_bytes([1; 32])]);
        let forwarder = Viewer::Forwarder {
            peer: &b,
            peer_groups: &groups,
        };
        assert!(!visible("p", &audience, &grant, &forwarder));
    }

    #[test]
    fn a_group_publication_is_hidden_from_a_relay() {
        let audience = group(1, &["a"]);
        assert!(!visible(
            "p",
            &audience,
            &Grant::everything(),
            &Viewer::Relay
        ));
    }

    #[test]
    fn a_forwarder_sees_granted_but_never_peers_publications() {
        let grant = Grant::everything();
        let a = "a".to_string();
        let groups = BTreeSet::from([PeerGroupId::from_bytes([1; 32])]);
        let forwarder = Viewer::Forwarder {
            peer: &a,
            peer_groups: &groups,
        };
        let peers = AudienceKind::Peers(BTreeSet::from([a.clone()]));
        assert!(!visible("p", &peers, &grant, &forwarder));
        assert!(visible("p", &AudienceKind::Granted, &grant, &forwarder));
    }

    #[test]
    fn visible_paths_list_exactly_what_a_link_sees() {
        let granted = AudienceKind::<String>::Granted;
        let peers = AudienceKind::Peers(BTreeSet::from(["a".to_string()]));
        let publications = [("live/x/public", &granted), ("live/x/secret", &peers)];
        let grant = Grant::everything();
        let (a, b) = ("a".to_string(), "b".to_string());

        let for_a = visible_paths(publications, &grant, Viewer::Direct(&a));
        assert!(for_a.matches("live/x/public"));
        assert!(for_a.matches("live/x/secret"));
        assert!(
            !for_a.matches("live/y/learned"),
            "a path nobody published here"
        );

        let for_b = visible_paths(publications, &grant, Viewer::Direct(&b));
        assert!(for_b.matches("live/x/public"));
        assert!(!for_b.matches("live/x/secret"));

        let relay = visible_paths(publications, &grant, Viewer::Relay);
        assert!(relay.matches("live/x/public"));
        assert!(!relay.matches("live/x/secret"));
    }

    #[test]
    fn visible_paths_leave_out_a_publication_above_a_hidden_one() {
        let granted = AudienceKind::<String>::Granted;
        let peers = AudienceKind::Peers(BTreeSet::from(["a".to_string()]));
        let publications = [
            ("live/x", &granted),
            ("live/x/secret", &peers),
            ("live/y", &granted),
        ];
        let grant = Grant::everything();
        let (a, b) = ("a".to_string(), "b".to_string());

        let for_a = visible_paths(publications, &grant, Viewer::Direct(&a));
        assert!(for_a.matches("live/x") && for_a.matches("live/x/secret"));

        let for_b = visible_paths(publications, &grant, Viewer::Direct(&b));
        assert!(
            !for_b.matches("live/x"),
            "its prefix would cover the hidden path"
        );
        assert!(!for_b.matches("live/x/secret"));
        assert!(for_b.matches("live/y"));
    }

    #[test]
    fn a_setup_token_out_of_band_becomes_the_token() {
        let token = token::setup_token("from-setup");
        for target in [
            "/studio",
            "/studio?jwt=from-setup",
            "/studio?jwt=from-setup&x=1",
        ] {
            let request = SessionRequest::from_setup(target, Some((token.kind, &token.value)));
            assert_eq!(request.path(), "studio");
            assert_eq!(request.token(), Some("from-setup"), "{target}");
        }
    }

    /// A session that presents two different tokens presents an unusable credential, which a policy refuses.
    #[test]
    fn two_different_tokens_are_an_unusable_credential() {
        let token = token::setup_token("from-setup");
        for target in [
            "/studio?jwt=from-query",
            "/studio?token=from-query",
            "/studio?jwt=from-setup&token=other",
        ] {
            let request = SessionRequest::from_setup(target, Some((token.kind, &token.value)));
            assert_eq!(request.token(), None, "{target}");
            assert!(request.presents_credential(), "{target}");
        }
        for target in ["/studio?jwt=a&token=b", "/studio?jwt=a&jwt=b"] {
            for request in [
                SessionRequest::new(target),
                SessionRequest::from_setup(target, None),
            ] {
                assert_eq!(request.token(), None, "{target}");
                assert!(request.presents_credential(), "{target}");
            }
        }
        let same = SessionRequest::new("/studio?jwt=a&token=a");
        assert_eq!(same.token(), Some("a"));
    }

    /// A SETUP token of another kind, or not UTF-8, is a credential with no token, query or not.
    #[test]
    fn an_unusable_setup_token_is_still_a_credential() {
        let other = moq_net::setup::Token::OUT_OF_BAND + 1;
        let kind = moq_net::setup::Token::OUT_OF_BAND;
        for (target, token) in [
            ("/studio?jwt=from-query", (other, &b"x"[..])),
            ("/studio", (other, &b"x"[..])),
            ("/studio?token=t", (kind, &[0xff, 0xfe][..])),
        ] {
            let request = SessionRequest::from_setup(target, Some(token));
            assert_eq!(request.token(), None, "{target}");
            assert!(request.presents_credential(), "{target}");
            assert!(format!("{request:?}").contains("<redacted>"));
            let moved = request.with_path("/elsewhere");
            assert_eq!(moved.path(), "elsewhere");
            assert!(moved.presents_credential() && moved.token().is_none());
        }
        let anonymous = SessionRequest::from_setup("/studio", None);
        assert_eq!(anonymous.token(), None);
        assert!(!anonymous.presents_credential());
        let queried = SessionRequest::from_setup("/studio?jwt=q", None);
        assert!(queried.presents_credential());
        let moved = queried.with_path("/live/a/cam?jwt=x");
        assert_eq!(moved.path(), "live/a/cam?jwt=x");
        assert_eq!(moved.token(), Some("q"));
        let plain = SessionRequest::default().with_path("live/a/cam?jwt=x");
        assert_eq!(plain.token(), None, "a token in the path is no token");
        assert!(!plain.presents_credential());
    }

    #[test]
    fn debug_output_redacts_a_setup_token() {
        let token = token::setup_token("secret-setup");
        let request = SessionRequest::from_setup("/studio", Some((token.kind, &token.value)));
        let printed = format!("{request:?}");
        assert!(!printed.contains("secret"), "{printed}");
        assert!(printed.contains("<redacted>"), "{printed}");
        assert!(
            !format!("{:?}", SessionRequest::new("/studio")).contains("<redacted>"),
            "no token, nothing to redact"
        );
    }
}
