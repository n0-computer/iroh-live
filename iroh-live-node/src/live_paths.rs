//! The `<root>/<peer>/<name>` path convention.
//!
//! The node takes any path. [`LivePaths`] puts a peer's broadcasts under
//! `<root>/<peer>/`, and as a [`PathOwnership`] rule lets a peer publish only
//! there, so no peer can publish at a path that names another.
//!
//! Room paths (`rooms/...`) belong to `iroh-live-rooms`.

use iroh::EndpointId;
use moq_ext_access::PathOwnership;
use moq_net::{Path, Prefix, Prefixes, broadcast};
use n0_error::e;

use crate::{
    Audience, BroadcastTicket, Error, Grant, Node, NodeConfig,
    policy::{self, PeerRequest, Policy},
};

/// The root of a convention that names none.
const DEFAULT_ROOT: &str = "live";

/// The `<root>/<peer>/<name>` convention, with the root `live` by default.
///
/// Two peers with different roots do not see each other's broadcasts: the
/// node reports [`NotGranted`](Error::NotGranted).
///
/// # Examples
///
/// ```
/// use iroh_live_node::LivePaths;
///
/// let live_paths = LivePaths::default();
/// let peer = iroh::SecretKey::generate().public();
/// let path = live_paths.path_for(peer, "studio")?;
/// assert_eq!(path.as_str(), format!("live/{peer}/studio"));
/// assert_eq!(live_paths.peer_and_name(&path), Some((peer, "studio")));
/// # Ok::<(), iroh_live_node::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LivePaths {
    root: String,
}

impl Default for LivePaths {
    fn default() -> Self {
        Self::with_root(DEFAULT_ROOT)
    }
}

impl LivePaths {
    /// Creates the convention under `root`.
    ///
    /// # Panics
    ///
    /// Panics unless `root` is one valid path segment: not empty, no `/`, and
    /// not a wildcard.
    #[must_use]
    pub fn with_root(root: impl Into<String>) -> Self {
        let root = root.into();
        assert!(
            !root.is_empty() && !root.contains('/') && root.parse::<Prefix>().is_ok(),
            "the root of the live paths is one valid path segment, not {root:?}"
        );
        Self { root }
    }

    /// Returns the first segment of every path in this convention.
    #[must_use]
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Returns the path of `peer`'s broadcast `name`: `<root>/<peer>/<name>`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidPath`] if `name` is empty, has an empty
    /// segment, or makes no valid path.
    pub fn path_for(&self, peer: EndpointId, name: &str) -> Result<Path, Error> {
        let invalid = || {
            e!(Error::InvalidPath {
                path: name.to_owned()
            })
        };
        if name.is_empty() || name.split('/').any(str::is_empty) {
            return Err(invalid());
        }
        let path = format!("{}/{peer}/{name}", self.root);
        path.parse::<Prefix>().map_err(|_| invalid())?;
        Path::new(&path).map_err(|_| invalid())
    }

    /// Splits a path of this convention into the peer and the name.
    ///
    /// The inverse of [`path_for`](Self::path_for). Returns `None` for a path
    /// elsewhere, one whose second segment is not an endpoint id in its
    /// canonical hex spelling, or one without a name.
    #[must_use]
    pub fn peer_and_name<'a>(&self, path: &'a Path) -> Option<(EndpointId, &'a str)> {
        let (peer, name) = path
            .as_str()
            .strip_prefix(&self.root)?
            .strip_prefix('/')?
            .split_once('/')?;
        let id: EndpointId = peer.parse().ok()?;
        (id.to_string() == peer && !name.is_empty()).then_some((id, name))
    }

    /// Returns a policy that admits every peer with its [`grant`] under this convention.
    ///
    /// Narrow it with [`Policy::filter`], and call `Node::reauthorize` when
    /// the filter's state changes. To let peers publish room broadcasts too,
    /// pass the pair of this convention and the room paths to [`policy()`].
    ///
    /// # Examples
    ///
    /// Admit only contacts:
    ///
    /// ```
    /// use std::collections::BTreeSet;
    ///
    /// use iroh_live_node::{LivePaths, NodeConfig, policy::Policy};
    /// use n0_watcher::{Watchable, Watcher};
    ///
    /// let contacts = Watchable::new(BTreeSet::<iroh::EndpointId>::new());
    /// let known = contacts.clone();
    /// let policy = LivePaths::default()
    ///     .policy()
    ///     .filter(move |request| known.get().contains(request.peer()));
    /// let config = NodeConfig::default().with_policy(policy);
    /// # drop((config, contacts));
    /// ```
    #[must_use]
    pub fn policy(&self) -> impl Policy<EndpointId> + Clone + use<> {
        policy(self.clone())
    }

    /// Returns the [`NodeConfig`] of a node on this convention, with its [`policy`](Self::policy).
    ///
    /// The config's [`path_ownership`](NodeConfig::path_ownership) is this
    /// convention, so ticket claims follow its
    /// [`owner_of`](PathOwnership::owner_of) rule.
    #[must_use]
    pub fn config(&self) -> NodeConfig {
        config(self.clone())
    }

    /// Publishes a broadcast at `<root>/<this node's id>/<name>` to granted sessions, and returns it.
    ///
    /// `B` is built from the route table's `broadcast::Producer`: a
    /// `LocalBroadcast`, or the producer itself. The audience is
    /// [`Audience::Granted`], which includes attached media relays.
    ///
    /// The publication lasts until the broadcast closes. A `LocalBroadcast`
    /// closes when it is closed or its last clone drops. A producer closes only
    /// when it is closed, since the node holds the broadcast open while it is
    /// published. To keep the [`Publication`](crate::Publication), or
    /// to publish to another audience, use [`Node::publish_with`] with
    /// [`path_for`](Self::path_for).
    ///
    /// # Errors
    ///
    /// Fails if something is already published under `name`, the name makes
    /// no valid path, or `B` cannot be built from the broadcast.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use iroh_live_node::{LivePaths, Node};
    /// use moq_net::broadcast;
    ///
    /// # fn run(node: Node) -> Result<(), Box<dyn std::error::Error>> {
    /// let live_paths = LivePaths::default();
    /// let producer: broadcast::Producer = live_paths.publish(&node, "studio")?;
    /// # drop(producer);
    /// # Ok(())
    /// # }
    /// ```
    pub fn publish<B>(&self, node: &Node, name: &str) -> Result<B, Error>
    where
        B: TryFrom<broadcast::Producer, Error: std::error::Error + Send + Sync + 'static>,
    {
        let path = self.path_for(node.id(), name)?;
        let (_publication, broadcast) = node.publish_with(path, Audience::Granted, |producer| {
            B::try_from(producer.clone())
        })?;
        Ok(broadcast)
    }

    /// Returns the ticket of `peer`'s broadcast `name`.
    ///
    /// Does not check that anything is published there.
    ///
    /// # Errors
    ///
    /// Fails like [`path_for`](Self::path_for).
    pub fn ticket_for(&self, peer: EndpointId, name: &str) -> Result<BroadcastTicket, Error> {
        Ok(BroadcastTicket::at(peer, self.path_for(peer, name)?))
    }
}

impl PathOwnership<EndpointId> for LivePaths {
    /// Returns `<root>/<peer>`, which covers every path beneath it.
    fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
        let prefix: Prefix = format!("{}/{peer}", self.root)
            .parse()
            .expect("the root and an endpoint id are valid path segments");
        Prefixes::from(prefix)
    }

    /// Returns the peer a path names, if [`path_for`](LivePaths::path_for) spells it that way.
    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        let path = Path::new(path).ok()?;
        let (peer, name) = self.peer_and_name(&path)?;
        (self.path_for(peer, name).ok()? == path).then_some(peer)
    }
}

/// Returns the grant a node gives `peer` under `rule`.
///
/// The peer may subscribe to anything, and publish only at the paths `rule`
/// says it [owns](PathOwnership::owned_paths).
#[must_use]
pub fn grant(rule: &impl PathOwnership<EndpointId>, peer: EndpointId) -> Grant {
    Grant::publish_under(rule.owned_paths(&peer))
}

/// Returns a policy that admits every peer with its [`grant`] under `rule`.
///
/// A pair of rules is their union. For example,
/// `policy((LivePaths::default(), RoomPaths))` lets every peer publish its
/// own broadcasts and its room broadcasts.
#[must_use]
pub fn policy(rule: impl PathOwnership<EndpointId> + Clone) -> impl Policy<EndpointId> + Clone {
    policy::from_fn(move |request: &PeerRequest| Ok(grant(&rule, *request.peer()).into()))
}

/// Returns the [`NodeConfig`] of a node on `rule`, with its [`policy()`].
///
/// The config's [`path_ownership`](NodeConfig::path_ownership) is `rule`
/// too, so [`Node::claim_path`] grants a peer the paths `rule` says it owns.
#[must_use]
pub fn config(rule: impl PathOwnership<EndpointId> + Clone) -> NodeConfig {
    NodeConfig::default()
        .with_policy(policy(rule.clone()))
        .with_path_ownership(rule)
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;
    use crate::SessionRequest;

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    /// A node configured from a rule claims only the paths that rule says a peer owns.
    #[tokio::test]
    async fn a_rules_config_claims_by_its_own_owner_rule() {
        let live_paths = LivePaths::with_root("cams");
        let config = live_paths.config();
        assert!(config.path_ownership.is_some(), "the config names no rule");
        let node = Node::new(crate::test_util::endpoint().await, config);
        let peer = id();

        let inside = live_paths.path_for(peer, "cam").expect("a path");
        node.claim_path(peer, &inside).expect("the rule's own path");
        // The generic rule would take this path, since one segment is the peer's id.
        let outside = Path::new(&format!("live/{peer}/cam")).expect("a path");
        let err = node
            .claim_path(peer, &outside)
            .expect_err("a path outside the rule");
        assert!(matches!(err, Error::NotOwner { .. }), "{err:#}");
        node.shutdown().await;
    }

    #[test]
    fn path_for_and_peer_and_name_invert() {
        let live_paths = LivePaths::default();
        let peer = id();
        for name in ["cam", "cam/hd", "call"] {
            let path = live_paths.path_for(peer, name).expect("a path");
            assert_eq!(live_paths.peer_and_name(&path), Some((peer, name)));
        }
        let elsewhere = Path::new(&format!("rooms/{peer}/cam")).expect("path");
        assert_eq!(live_paths.peer_and_name(&elsewhere), None);
        let other_root = LivePaths::with_root("fleet")
            .path_for(peer, "cam")
            .expect("path");
        assert_eq!(live_paths.peer_and_name(&other_root), None);
        assert_eq!(
            live_paths.peer_and_name(&Path::new("live/nobody/cam").expect("path")),
            None
        );
        assert_eq!(
            live_paths.peer_and_name(&Path::new(&format!("livestock/{peer}/cam")).expect("path")),
            None
        );
    }

    #[test]
    fn peer_and_name_wants_the_canonical_id() {
        let live_paths = LivePaths::default();
        let peer = id();
        let base32 = data_encoding::BASE32_NOPAD
            .encode(peer.as_bytes())
            .to_ascii_lowercase();
        let path = Path::new(&format!("live/{base32}/cam")).expect("path");
        assert_eq!(live_paths.peer_and_name(&path), None);
        let bare = Path::new(&format!("live/{peer}")).expect("path");
        assert_eq!(live_paths.peer_and_name(&bare), None);
    }

    #[test]
    fn the_grant_matches_only_the_peers_own_paths() {
        let live_paths = LivePaths::default();
        let (a, b) = (id(), id());
        let grant = grant(&live_paths, a);
        assert!(grant.allows_publish(live_paths.path_for(a, "cam").expect("path").as_str()));
        assert!(!grant.allows_publish(live_paths.path_for(b, "cam").expect("path").as_str()));
        assert!(grant.allows_subscribe("anything/at/all"));
    }

    #[test]
    fn the_live_paths_own_what_they_give() {
        let live_paths = LivePaths::default();
        let (peer, other) = (id(), id());
        let owned = live_paths.owned_paths(&peer);
        for name in ["cam", "cam/hd"] {
            let path = live_paths.path_for(peer, name).expect("a path");
            assert!(owned.matches(path.as_str()), "{path}");
            assert_eq!(live_paths.owner_of(path.as_str()), Some(peer), "{path}");
            assert!(
                !live_paths.owned_paths(&other).matches(path.as_str()),
                "{path}"
            );
        }
        assert_eq!(live_paths.owner_of(&format!("live/{peer}")), None);
        assert_eq!(
            live_paths.owner_of(&format!("rooms/{peer}/topic/cam")),
            None
        );
        assert_eq!(live_paths.owner_of(&format!("fleet/{peer}/cam")), None);
    }

    #[test]
    fn two_conventions_compose() {
        let (a, b) = (LivePaths::with_root("a"), LivePaths::with_root("b"));
        let peer = id();
        let request = PeerRequest::new(peer, SessionRequest::default(), policy::Event::Connect);
        let grant = n0_future::future::block_on(Policy::decide(&policy((a, b)), &request))
            .expect("admitted")
            .grant;
        assert!(grant.allows_publish(&format!("a/{peer}/cam")));
        assert!(grant.allows_publish(&format!("b/{peer}/cam")));
        assert!(!grant.allows_publish(&format!("c/{peer}/cam")));
    }

    #[test]
    #[should_panic(expected = "one valid path segment")]
    fn with_root_panics_on_a_bad_root() {
        let _ = LivePaths::with_root("a/b");
    }

    #[test]
    fn names_that_make_no_path_fail() {
        let live_paths = LivePaths::default();
        let peer = id();
        for name in ["", "a//b", "/a", "a/", "*", "a/**"] {
            let err = live_paths.path_for(peer, name).expect_err(name);
            assert!(matches!(err, Error::InvalidPath { .. }), "{name}: {err:#}");
            assert!(live_paths.ticket_for(peer, name).is_err(), "{name}");
        }
    }

    /// Returns the grant `policy` gives `peer` at its connect.
    fn decided(policy: &impl Policy<EndpointId>, peer: EndpointId) -> Grant {
        let request = PeerRequest::new(peer, SessionRequest::default(), policy::Event::Connect);
        n0_future::future::block_on(Policy::decide(policy, &request))
            .expect("admitted")
            .grant
    }

    #[test]
    fn the_live_paths_methods_match_the_free_functions() {
        let live_paths = LivePaths::with_root("fleet");
        let peer = id();
        assert_eq!(
            decided(&live_paths.policy(), peer),
            grant(&live_paths, peer)
        );
        let config = live_paths.config();
        let policy = config.policy.expect("a policy");
        assert_eq!(decided(&policy, peer), grant(&live_paths, peer));
    }

    #[test]
    fn the_policy_gives_each_peer_its_own_paths() {
        let live_paths = LivePaths::default();
        let policy = live_paths.policy();
        let (a, b) = (id(), id());
        let for_a = decided(&policy, a);
        let for_b = decided(&policy, b);
        let cam_of = |peer| live_paths.path_for(peer, "cam").expect("path");
        assert!(for_a.allows_publish(cam_of(a).as_str()));
        assert!(!for_a.allows_publish(cam_of(b).as_str()));
        assert!(for_b.allows_publish(cam_of(b).as_str()));
        assert!(!for_b.allows_publish(cam_of(a).as_str()));
    }

    #[test]
    fn a_pair_of_rules_grants_and_configures_both() {
        let both = (LivePaths::with_root("a"), LivePaths::with_root("b"));
        let (peer, other) = (id(), id());
        let granted = grant(&both, peer);
        assert!(granted.allows_publish(&format!("a/{peer}/cam")));
        assert!(granted.allows_publish(&format!("b/{peer}/cam")));
        assert!(!granted.allows_publish(&format!("a/{other}/cam")));
        assert!(!granted.allows_publish(&format!("c/{peer}/cam")));
        assert!(granted.allows_subscribe("anything"));
        let policy = config(both).policy.expect("a policy");
        assert_eq!(decided(&policy, peer), granted);
    }

    #[test]
    fn a_ticket_round_trips_a_name_with_reserved_characters() {
        let live_paths = LivePaths::default();
        let peer = id();
        for name in [
            "my cam",
            "a?b=c#d",
            "x%20y",
            "caf\u{e9}/\u{1f600}",
            "a+b&c",
            "~",
        ] {
            let ticket = live_paths.ticket_for(peer, name).expect(name);
            let text = ticket.to_string();
            assert!(text.is_ascii(), "{text}");
            let parsed: BroadcastTicket = text.parse().expect(&text);
            assert_eq!(parsed, ticket, "{name}");
            assert_eq!(parsed.peer(), peer);
            assert_eq!(
                live_paths.peer_and_name(parsed.path()),
                Some((peer, name)),
                "{name}"
            );
            assert_eq!(
                live_paths.owner_of(parsed.path().as_str()),
                Some(peer),
                "{name}"
            );
        }
    }
}
