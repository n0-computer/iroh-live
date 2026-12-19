//! Access control for moq nodes, independent of the transport.
//!
//! - [`Grant`]: what a session may subscribe to and publish.
//! - [`SessionRequest`]: what a peer asked for when it opened a session.
//! - [`Direction`]: which side opened a session.
//! - [`Audience`]: who may see a publication, generic over the peer id.
//! - [`PeerGroupId`]: identifies a peer group, a member list that shares the
//!   paths under a root such as `rooms/<room id>`.
//! - [`ResolvedAudience`]: a snapshot of an [`Audience`], with the current set of
//!   peers.
//! - [`visible_paths`]: the paths a link may see, given its [`LinkRole`].
//! - [`policy`]: who may hold a session, and with which [`Grant`].
//! - [`MEDIA_RELAY_ROLE`]: marks a session that a media relay dials, which
//!   passes what it reads on to its clients.
//!
//! The default build has no JWT or crypto stack. The `jwt` feature adds
//! `policy::JwtVerifier` on moq-auth, and the `rcan` feature adds
//! `policy::RcanVerifier` on ed25519 capability chains in rcan's delegation
//! format version 2. No `rcan` type is part of the public API.

#![forbid(unsafe_code)]

use std::{
    collections::BTreeSet,
    fmt::{self, Debug, Display},
    hash::Hash,
    time::SystemTime,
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
/// A grant has the shape of moq's session grant, so a token means the same
/// thing to a node and to a media relay. Each member is a path prefix that
/// covers the path and every path beneath it, and the empty prefix covers
/// everything. A node or media relay may cut the publish half further, such
/// as to the paths that name the peer.
///
/// This is the policy-level grant. A node derives moq's grant for each link
/// from it and from the audiences of its publications.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grant {
    /// The paths the peer may subscribe to.
    pub subscribe: Prefixes,
    /// The paths the peer may publish into the node's route table.
    pub publish: Prefixes,
    /// When the grant ends, such as when the token it came from expires.
    ///
    /// The node then asks its policy again. `None` means the grant never ends.
    pub expires: Option<SystemTime>,
}

impl Grant {
    /// Returns a grant that allows everything in both directions.
    ///
    /// iroh-live nodes and media relays refuse it as a session's grant, since
    /// it publishes above the paths that name a peer.
    #[must_use]
    pub fn everything() -> Self {
        Self {
            subscribe: Prefixes::all(),
            publish: Prefixes::all(),
            expires: None,
        }
    }

    /// Returns a grant to subscribe to everything and publish nothing.
    #[must_use]
    pub fn subscribe_only() -> Self {
        Self {
            subscribe: Prefixes::all(),
            publish: Prefixes::new(),
            expires: None,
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
            expires: None,
        }
    }

    /// Returns a grant that allows nothing in either direction.
    #[must_use]
    pub fn nothing() -> Self {
        Self {
            subscribe: Prefixes::new(),
            publish: Prefixes::new(),
            expires: None,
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
    ///
    /// The result ends at the earlier of the two expiries.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let mut union = self.clone();
        union.subscribe.extend(other.subscribe.iter().cloned());
        union.publish.extend(other.publish.iter().cloned());
        union.expires = match (self.expires, other.expires) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        union
    }

    /// Returns this grant with its end set to `expires`.
    #[must_use]
    pub fn with_expires(mut self, expires: SystemTime) -> Self {
        self.expires = Some(expires);
        self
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
/// moq-lite-07 carries the token in its SETUP. Older versions have no token
/// field there, so their clients put it in the `jwt` query of the setup path,
/// which [`SessionRequest`] still reads.
pub mod token {
    use moq_net::setup::Token;

    /// Returns `token` as the MoQ SETUP carries it.
    #[must_use]
    pub fn setup_token(token: &str) -> Token {
        Token {
            kind: Token::OUT_OF_BAND,
            value: token.as_bytes().to_vec(),
        }
    }

    /// Returns the setup target for `path`.
    ///
    /// `path` is a URL path, without its query. Escapes it already holds stay
    /// as they are. Characters a URL path cannot hold, such as a space or
    /// `?`, are percent-encoded.
    #[must_use]
    pub fn setup_url(path: &str) -> String {
        let mut url = url::Url::parse("moqt://setup/").expect("a valid URL");
        url.set_path(&format!("/{}", path.trim_start_matches('/')));
        url.path().to_owned()
    }
}

/// What a peer asked for when it opened a session.
///
/// Its `Debug` output redacts query values and the token, so a request is
/// safe to log.
#[derive(Clone, Default)]
pub struct SessionRequest {
    path: String,
    query: Vec<(String, String)>,
    credential: Credential,
}

/// The credential a peer presented outside the request target.
#[derive(Clone, Default)]
enum Credential {
    /// No credential outside the target; the query's token counts, if any.
    #[default]
    InQuery,
    /// A token, such as the out-of-band token of a MoQ SETUP.
    Token(String),
    /// A credential no verifier can read, such as two different tokens.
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
    /// Only a UTF-8 token of type [`moq_net::setup::Token::OUT_OF_BAND`] that
    /// agrees with any query token becomes the request's token. Any other
    /// token, or two different tokens in the query, is unusable: the request
    /// has no [`token`](Self::token) but still
    /// [presents a credential](Self::presents_credential), so a policy refuses
    /// it rather than treating the peer as anonymous.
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
    /// `path` is taken literally, not as a request target: a `?` in it never
    /// starts a query.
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

    /// Reports whether the peer dialed with the [media relay role](MEDIA_RELAY_ROLE).
    #[must_use]
    pub fn is_media_relay(&self) -> bool {
        self.query(ROLE_QUERY_KEY) == Some(MEDIA_RELAY_ROLE)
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
    /// A peer for which this is false is anonymous.
    #[must_use]
    pub fn presents_credential(&self) -> bool {
        matches!(self.credential, Credential::Unusable) || self.token().is_some()
    }
}

/// The query key of the role a peer dials with, as in `role=media-relay` on its SETUP path.
pub const ROLE_QUERY_KEY: &str = "role";

/// The role value a node with the media relay role dials with.
///
/// A media relay passes the broadcasts it reads on to every client it
/// admits. It would serve a publication meant for chosen peers to all of
/// them, so a node offers a session dialed with this role only its
/// [`Audience::Granted`] publications (see [`LinkRole::MediaRelay`]). A media
/// relay that pulls the broadcast a ticket names dials the publisher with
/// this role. [`SessionRequest::is_media_relay`] reads it.
pub const MEDIA_RELAY_ROLE: &str = "media-relay";

/// Identifies a peer group on the node that holds it.
///
/// A peer group is a member list that shares the paths under a root, such as
/// the members of a call under `rooms/<room id>`. A publication for the members only has
/// the audience [`Audience::PeerGroup`] with the group's id.
///
/// A node picks each id at random. So an audience that names a peer group
/// which has ended, or one on another node, never includes the members of a
/// different peer group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PeerGroupId(pub u64);

/// Who may see a publication.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Audience<P: PeerId> {
    /// Every session whose grant covers the path, media relays included.
    Granted,
    /// Only these peers.
    ///
    /// The publisher changes the set by setting a new audience. A node never
    /// offers such a publication to a media relay or
    /// a session with the [media relay role](MEDIA_RELAY_ROLE), since either serves what it reads to
    /// everyone it admits.
    ///
    /// Still, never put a media relay's endpoint id in the set. A relay that
    /// dials as an ordinary peer would then see the publication, and so would
    /// a media relay that reads from an older publisher that does not know
    /// the [`MEDIA_RELAY_ROLE`] value.
    Peers(BTreeSet<P>),
    /// Only the current members of the peer group with this id.
    ///
    /// The node looks the members up in its own record of the peer group.
    /// [`visible_paths`] never offers such a publication to a media relay,
    /// but a node may offer it to a media relay it trusts to keep each member
    /// to the paths that name it.
    PeerGroup(PeerGroupId),
}

impl<P: PeerId> Audience<P> {
    /// Returns an audience of `peers`.
    ///
    /// ```
    /// use moq_ext_access::Audience;
    ///
    /// let only_bob: Audience<&str> = Audience::peers(["bob"]);
    /// ```
    #[must_use]
    pub fn peers(peers: impl IntoIterator<Item = P>) -> Self {
        Self::Peers(peers.into_iter().collect())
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

/// An [`Audience`] resolved as of now: a peer group resolved to its current members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedAudience<P: PeerId> {
    /// See [`Audience::Granted`].
    Granted,
    /// The current peers of an [`Audience::Peers`] or members of an [`Audience::PeerGroup`].
    Peers(BTreeSet<P>),
}

impl<P: PeerId> ResolvedAudience<P> {
    /// Returns a snapshot of `audience`, with `members` looking up a peer group's members.
    ///
    /// `members` is called only for an [`Audience::PeerGroup`], with its id.
    /// The snapshot of a peer group is a [`Peers`](Self::Peers) set of its
    /// members.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::collections::BTreeSet;
    ///
    /// use moq_ext_access::{Audience, PeerGroupId, ResolvedAudience};
    ///
    /// let audience: Audience<&str> = Audience::peers(["bob"]);
    /// let kind = ResolvedAudience::of(&audience, |_| BTreeSet::new());
    /// assert_eq!(kind, ResolvedAudience::Peers(BTreeSet::from(["bob"])));
    /// let group: Audience<&str> = Audience::PeerGroup(PeerGroupId(1));
    /// let kind = ResolvedAudience::of(&group, |_| BTreeSet::from(["alice"]));
    /// assert_eq!(kind, ResolvedAudience::Peers(BTreeSet::from(["alice"])));
    /// ```
    #[must_use]
    pub fn of(audience: &Audience<P>, members: impl FnOnce(&PeerGroupId) -> BTreeSet<P>) -> Self {
        match audience {
            Audience::Granted => Self::Granted,
            Audience::Peers(peers) => Self::Peers(peers.clone()),
            Audience::PeerGroup(id) => Self::Peers(members(id)),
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
pub enum LinkKind {
    /// A session with a peer, dialed or accepted.
    Direct,
    /// A media relay, which gets the [`Audience::Granted`] publications.
    Relay,
}

/// The link that [`visible_paths`] works out the visible publications for.
#[derive(Debug)]
pub enum LinkRole<'a, P: PeerId> {
    /// A session with this peer, dialed or accepted.
    Direct(&'a P),
    /// A media relay, which gets only the [`Audience::Granted`] publications.
    ///
    /// That is a media relay this node attached, or a session a peer dialed
    /// with the [media relay role](MEDIA_RELAY_ROLE), which sees them only
    /// within the session's grant.
    MediaRelay,
}

/// Returns the paths of `publications` that the link with `role` may see, as prefixes.
///
/// A publication is visible when the link's `grant` covers its path and its
/// audience includes the link. A media relay, attached or dialing, sees only
/// `Granted` publications, and a direct link is in a `Peers` audience when
/// its peer is in the set. A peer group's audience arrives here as `Peers`,
/// see [`ResolvedAudience::of`].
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
    publications: impl IntoIterator<Item = (&'a str, &'a ResolvedAudience<P>)>,
    grant: &Grant,
    role: LinkRole<'_, P>,
) -> Prefixes {
    let (shown, hidden): (Vec<_>, Vec<_>) = publications
        .into_iter()
        .partition(|(path, audience)| visible(path, audience, grant, &role));
    shown
        .into_iter()
        .filter_map(|(path, _)| path.parse::<Prefix>().ok())
        .filter(|prefix| !hidden.iter().any(|(path, _)| prefix.matches(path)))
        .collect()
}

/// Reports whether a publication at `path` for `audience` belongs on a link.
fn visible<P: PeerId>(
    path: &str,
    audience: &ResolvedAudience<P>,
    grant: &Grant,
    role: &LinkRole<'_, P>,
) -> bool {
    if !grant.allows_subscribe(path) {
        return false;
    }
    match (audience, role) {
        (ResolvedAudience::Granted, _) => true,
        (ResolvedAudience::Peers(peers), LinkRole::Direct(peer)) => peers.contains(*peer),
        (ResolvedAudience::Peers(_), LinkRole::MediaRelay) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_union_of_grants_ends_at_the_earlier_expiry() {
        let soon = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
        let later = soon + std::time::Duration::from_secs(10);
        let (a, b) = (
            Grant::everything().with_expires(soon),
            Grant::nothing().with_expires(later),
        );
        assert_eq!(a.union(&b).expires, Some(soon));
        assert_eq!(b.union(&a).expires, Some(soon));
        assert_eq!(Grant::nothing().union(&b).expires, Some(later));
        assert_eq!(Grant::nothing().union(&Grant::nothing()).expires, None);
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
    fn the_media_relay_role_rides_the_setup_path() {
        assert!(SessionRequest::new("/?role=media-relay").is_media_relay());
        assert!(SessionRequest::new("/studio?jwt=t&role=media-relay").is_media_relay());
        assert!(!SessionRequest::new("/studio?role=viewer").is_media_relay());
        assert!(!SessionRequest::new("/studio").is_media_relay());
        let url = format!("/studio?{ROLE_QUERY_KEY}={MEDIA_RELAY_ROLE}");
        assert!(SessionRequest::new(&url).is_media_relay());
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
    fn a_token_in_the_setup_query_is_read() {
        assert_eq!(SessionRequest::new("/?jwt=a%2Bb").token(), Some("a+b"));
        assert_eq!(token::setup_token("a+b").value, b"a+b");
    }

    #[test]
    fn a_setup_url_is_the_path() {
        assert_eq!(token::setup_url(""), "/");
        assert_eq!(token::setup_url("studio/cam"), "/studio/cam");
        assert_eq!(token::setup_url("/studio"), "/studio");
    }

    #[test]
    fn a_setup_url_encodes_what_a_path_cannot_hold() {
        assert_eq!(token::setup_url("my cam?x#y"), "/my%20cam%3Fx%23y");
        // An escape the path already holds is not encoded twice.
        assert_eq!(token::setup_url("my%20cam"), "/my%20cam");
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
            expires: None,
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
        let granted = ResolvedAudience::<String>::Granted;
        let peers = ResolvedAudience::Peers(BTreeSet::from(["a".to_string()]));
        let a = "a".to_string();
        let b = "b".to_string();
        assert!(visible("p", &granted, &grant, &LinkRole::Direct(&b)));
        assert!(visible("p", &peers, &grant, &LinkRole::Direct(&a)));
        assert!(!visible("p", &peers, &grant, &LinkRole::Direct(&b)));
        assert!(visible("p", &granted, &grant, &LinkRole::MediaRelay));
        assert!(!visible("p", &peers, &grant, &LinkRole::MediaRelay));
        let none = Grant::nothing();
        assert!(!visible("p", &granted, &none, &LinkRole::Direct(&a)));
        assert!(!visible("p", &granted, &none, &LinkRole::MediaRelay));
    }

    #[test]
    fn visible_paths_list_exactly_what_a_link_sees() {
        let granted = ResolvedAudience::<String>::Granted;
        let peers = ResolvedAudience::Peers(BTreeSet::from(["a".to_string()]));
        let publications = [("live/x/public", &granted), ("live/x/secret", &peers)];
        let grant = Grant::everything();
        let (a, b) = ("a".to_string(), "b".to_string());

        let for_a = visible_paths(publications, &grant, LinkRole::Direct(&a));
        assert!(for_a.matches("live/x/public"));
        assert!(for_a.matches("live/x/secret"));
        assert!(
            !for_a.matches("live/y/learned"),
            "a path nobody published here"
        );

        let for_b = visible_paths(publications, &grant, LinkRole::Direct(&b));
        assert!(for_b.matches("live/x/public"));
        assert!(!for_b.matches("live/x/secret"));

        let relay = visible_paths(publications, &grant, LinkRole::MediaRelay);
        assert!(relay.matches("live/x/public"));
        assert!(!relay.matches("live/x/secret"));
    }

    #[test]
    fn visible_paths_leave_out_a_publication_above_a_hidden_one() {
        let granted = ResolvedAudience::<String>::Granted;
        let peers = ResolvedAudience::Peers(BTreeSet::from(["a".to_string()]));
        let publications = [
            ("live/x", &granted),
            ("live/x/secret", &peers),
            ("live/y", &granted),
        ];
        let grant = Grant::everything();
        let (a, b) = ("a".to_string(), "b".to_string());

        let for_a = visible_paths(publications, &grant, LinkRole::Direct(&a));
        assert!(for_a.matches("live/x") && for_a.matches("live/x/secret"));

        let for_b = visible_paths(publications, &grant, LinkRole::Direct(&b));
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
