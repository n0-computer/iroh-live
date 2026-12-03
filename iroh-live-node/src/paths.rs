//! Path conventions: where a publisher's named broadcasts go.
//!
//! The node takes any path. A [`PathConvention`] turns a publisher and a
//! name into a path, and a [`PathOwnership`] rule says which peer owns a
//! path. [`LivePaths`], the `<root>/<peer>/<name>` convention, is both, and
//! is what a node uses unless [`NodeConfig::with_paths`] sets another.
//!
//! Room paths (`rooms/...`) belong to `iroh-live-rooms`.

use std::{fmt::Debug, sync::Arc};

use iroh::EndpointId;
use moq_ext_access::PathOwnership;
use moq_net::{Path, Prefix, Prefixes, broadcast};
use n0_error::e;

use crate::{Audience, BroadcastTicket, Error, Node};

/// Where a publisher's named broadcasts go.
///
/// [`LivePaths`] (`<root>/<publisher>/<name>`) implements it, and an
/// application implements it for a convention of its own. A convention that
/// peers publish into also implements [`PathOwnership`], so the node can
/// tell who owns a path. [`NodeConfig::with_paths`](crate::NodeConfig::with_paths)
/// takes such a convention.
///
/// # Examples
///
/// ```
/// use iroh::EndpointId;
/// use iroh_live_node::{Error, PathConvention, moq_net::Path};
///
/// /// Puts a peer's broadcasts at `stage/<peer>/<name>`.
/// #[derive(Debug, Clone)]
/// struct StagePaths;
///
/// impl PathConvention for StagePaths {
///     fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
///         Ok(format!("stage/{publisher}/{name}").try_into()?)
///     }
/// }
/// ```
pub trait PathConvention: Debug + Send + Sync + 'static {
    /// Returns the path of `publisher`'s broadcast `name`.
    ///
    /// # Errors
    ///
    /// Fails if `name` makes no valid path under the convention.
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error>;
}

impl<T: PathConvention + ?Sized> PathConvention for Arc<T> {
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
        (**self).path_for(publisher, name)
    }
}

/// A convention whose owners are known: a [`PathConvention`] that is also a [`PathOwnership`] rule.
///
/// Implemented for every type that implements both. A node holds its
/// convention as one, see [`NodeConfig::paths`](crate::NodeConfig::paths).
pub trait NodePaths: PathConvention + PathOwnership<EndpointId> {}

impl<T: PathConvention + PathOwnership<EndpointId>> NodePaths for T {}

/// The root of the live paths unless one is given.
const DEFAULT_ROOT: &str = "live";

/// The `<root>/<publisher>/<name>` convention, with the root `live` by default.
///
/// A peer owns `<root>/<its id>` and every path beneath it. Two peers with
/// different roots do not see each other's broadcasts: the node reports
/// [`NotGranted`](Error::NotGranted).
///
/// # Examples
///
/// ```
/// use iroh_live_node::{LivePaths, PathConvention};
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
    root: Prefix,
}

impl Default for LivePaths {
    fn default() -> Self {
        Self::with_root(DEFAULT_ROOT.parse().expect("a valid prefix"))
    }
}

impl LivePaths {
    /// Creates the convention under `root`, which may have several segments.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::{LivePaths, PathConvention};
    ///
    /// let fleet = LivePaths::with_root("fleet/eu".parse()?);
    /// let peer = iroh::SecretKey::generate().public();
    /// assert_eq!(
    ///     fleet.path_for(peer, "cam")?.as_str(),
    ///     format!("fleet/eu/{peer}/cam")
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn with_root(root: Prefix) -> Self {
        Self { root }
    }

    /// Returns the prefix every path of this convention starts with.
    #[must_use]
    pub fn root(&self) -> &Prefix {
        &self.root
    }

    /// Returns `<root>/<rest>`, or `rest` for the empty root.
    fn under_root(&self, rest: &str) -> String {
        match self.root.is_empty() {
            true => rest.to_owned(),
            false => format!("{}/{rest}", self.root),
        }
    }

    /// Splits a path of this convention into the publisher and the name.
    ///
    /// The inverse of [`path_for`](PathConvention::path_for). Returns `None`
    /// for a path elsewhere, one whose publisher segment is not an endpoint
    /// id in its canonical hex spelling, or one without a name.
    #[must_use]
    pub fn peer_and_name<'a>(&self, path: &'a Path) -> Option<(EndpointId, &'a str)> {
        let rest = match self.root.is_empty() {
            true => path.as_str(),
            false => path
                .as_str()
                .strip_prefix(self.root.as_str())?
                .strip_prefix('/')?,
        };
        let (peer, name) = rest.split_once('/')?;
        let id: EndpointId = peer.parse().ok()?;
        (id.to_string() == peer && !name.is_empty()).then_some((id, name))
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
    /// [`path_for`](PathConvention::path_for).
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
    /// Fails like [`path_for`](PathConvention::path_for).
    pub fn ticket_for(&self, peer: EndpointId, name: &str) -> Result<BroadcastTicket, Error> {
        Ok(BroadcastTicket::at(peer, self.path_for(peer, name)?))
    }
}

impl PathConvention for LivePaths {
    /// Returns `<root>/<publisher>/<name>`.
    ///
    /// Fails with [`Error::InvalidPath`] if `name` is empty, has an empty
    /// segment, or makes no valid path.
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
        let invalid = || {
            e!(Error::InvalidPath {
                path: name.to_owned()
            })
        };
        if name.is_empty() || name.split('/').any(str::is_empty) {
            return Err(invalid());
        }
        let path = self.under_root(&format!("{publisher}/{name}"));
        path.parse::<Prefix>().map_err(|_| invalid())?;
        Path::new(&path).map_err(|_| invalid())
    }
}

impl PathOwnership<EndpointId> for LivePaths {
    /// Returns `<root>/<peer>`, which covers every path beneath it.
    fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
        let prefix: Prefix = self
            .under_root(&peer.to_string())
            .parse()
            .expect("the root and an endpoint id make a valid prefix");
        Prefixes::from(prefix)
    }

    /// Returns the peer a path names, if [`path_for`](PathConvention::path_for) spells it that way.
    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        let path = Path::new(path).ok()?;
        let (peer, name) = self.peer_and_name(&path)?;
        (self.path_for(peer, name).ok()? == path).then_some(peer)
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;
    use crate::{
        Grant, NodeConfig, SessionRequest,
        policy::{self, PeerRequest, Policy, PublishOwnPaths},
    };

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    fn prefix(text: &str) -> Prefix {
        text.parse().expect("a prefix")
    }

    /// A node on another convention claims only the paths that convention says a peer owns.
    #[tokio::test]
    async fn a_nodes_convention_decides_its_claims() {
        let live_paths = LivePaths::with_root(prefix("cams"));
        let config = NodeConfig::default().with_paths(live_paths.clone());
        let node = Node::new(crate::test_util::endpoint().await, config);
        let peer = id();

        let inside = live_paths.path_for(peer, "cam").expect("a path");
        node.claim_path(peer, &inside)
            .expect("the convention's own path");
        // No rule covers it, so the generic rule decides: one segment is the peer's id.
        let outside = Path::new(&format!("live/{peer}/cam")).expect("a path");
        node.claim_path(peer, &outside)
            .expect("a path no rule covers");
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
        let other_root = LivePaths::with_root(prefix("fleet"))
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

    /// A root of two segments names, parses and owns the same paths.
    #[test]
    fn a_root_of_several_segments_round_trips() {
        let live_paths = LivePaths::with_root(prefix("fleet/eu"));
        let (peer, other) = (id(), id());
        let path = live_paths.path_for(peer, "cam/hd").expect("a path");
        assert_eq!(path.as_str(), format!("fleet/eu/{peer}/cam/hd"));
        assert_eq!(live_paths.peer_and_name(&path), Some((peer, "cam/hd")));
        assert_eq!(live_paths.owner_of(path.as_str()), Some(peer));
        assert!(live_paths.owned_paths(&peer).matches(path.as_str()));
        assert!(!live_paths.owned_paths(&other).matches(path.as_str()));
        let shallow = Path::new(&format!("fleet/{peer}/cam")).expect("a path");
        assert_eq!(live_paths.peer_and_name(&shallow), None);
        assert_eq!(live_paths.owner_of(shallow.as_str()), None);
    }

    #[test]
    fn the_empty_root_puts_the_publisher_first() {
        let live_paths = LivePaths::with_root(Prefix::all());
        let peer = id();
        let path = live_paths.path_for(peer, "cam").expect("a path");
        assert_eq!(path.as_str(), format!("{peer}/cam"));
        assert_eq!(live_paths.peer_and_name(&path), Some((peer, "cam")));
        assert_eq!(live_paths.owner_of(path.as_str()), Some(peer));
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
        let grant = live_paths.grant_for(&a);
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
    fn publish_own_paths_gives_each_peer_its_own_paths() {
        let live_paths = LivePaths::default();
        let policy = PublishOwnPaths(live_paths.clone());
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
    fn a_pair_of_conventions_grants_both() {
        let both = (
            LivePaths::with_root(prefix("a")),
            LivePaths::with_root(prefix("b")),
        );
        let (peer, other) = (id(), id());
        let granted = decided(&PublishOwnPaths(both), peer);
        assert!(granted.allows_publish(&format!("a/{peer}/cam")));
        assert!(granted.allows_publish(&format!("b/{peer}/cam")));
        assert!(!granted.allows_publish(&format!("a/{other}/cam")));
        assert!(!granted.allows_publish(&format!("c/{peer}/cam")));
        assert!(granted.allows_subscribe("anything"));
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
