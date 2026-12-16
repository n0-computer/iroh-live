//! Path conventions: where a publisher's named broadcasts go.

use iroh::EndpointId;
use moq_ext_access::PathOwnership;
use moq_net::{Path, Prefix, Prefixes};
use n0_error::e;

use crate::{BroadcastTicket, Error, publish::check_name};

/// A rule that places each publisher's named broadcasts at paths, and says who owns a path.
///
/// [`Node::publish`](crate::Node::publish)`("cam")` asks the node's
/// convention for the path of its own broadcast `cam`, and
/// [`Node::path_for`](crate::Node::path_for) asks it for a peer's. As a
/// [`PathOwnership`] rule, the convention also tells the node who owns a
/// path: inside the convention's domain, a peer may publish only at the paths
/// it owns. [`LivePaths`], with `live/<peer>/<name>`, is the default.
///
/// Publish at paths that no peer owns, such as a shared space that a token
/// grants, with [`Node::publish_at`](crate::Node::publish_at).
///
/// # Examples
///
/// ```
/// use iroh::EndpointId;
/// use iroh_live_node::{
///     Error, PathConvention, PathOwnership,
///     moq_net::{Path, Prefix, Prefixes},
/// };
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
///
/// impl PathOwnership<EndpointId> for StagePaths {
///     fn domain(&self) -> Prefixes {
///         Prefixes::from("stage".parse::<Prefix>().expect("a prefix"))
///     }
///
///     fn owned_paths(&self, peer: &EndpointId, within: &Prefixes) -> Prefixes {
///         Prefixes::from(format!("stage/{peer}").parse::<Prefix>().expect("a prefix"))
///             .intersect(within)
///     }
///
///     fn owner_of(&self, path: &str) -> Option<EndpointId> {
///         path.strip_prefix("stage/")?.split('/').next()?.parse().ok()
///     }
/// }
/// ```
pub trait PathConvention: PathOwnership<EndpointId> {
    /// Returns the path of `publisher`'s broadcast `name`.
    ///
    /// # Errors
    ///
    /// Fails if `name` makes no valid path under the convention.
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error>;
}

/// A pair places names with its first convention.
///
/// As a [`PathOwnership`] rule a pair is the union of both, so
/// `(LivePaths::default(), Reserved(area))` keeps every peer and every claim
/// out of `area`.
impl<A: PathConvention, B: PathOwnership<EndpointId>> PathConvention for (A, B) {
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
        self.0.path_for(publisher, name)
    }
}

/// The root of the live paths unless one is given.
const DEFAULT_ROOT: &str = "live";

/// The `<root>/<publisher>/<name>` convention, with the root `live` by default.
///
/// A peer owns `<root>/<its id>` and every path beneath it.
///
/// # Examples
///
/// ```
/// use iroh_live_node::{LivePaths, PathConvention, PathOwnership};
///
/// let live_paths = LivePaths::default();
/// let peer = iroh::SecretKey::generate().public();
/// let path = live_paths.path_for(peer, "studio")?;
/// assert_eq!(path.as_str(), format!("live/{peer}/studio"));
/// assert_eq!(live_paths.owner_of(path.as_str()), Some(peer));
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
    /// Each path adds a peer's id and a name beneath the root, so
    /// [`NodeConfig::with_paths`](crate::NodeConfig::with_paths) refuses a
    /// root with more than [`Path::MAX_PARTS`] minus two segments.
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

    /// Returns the root the convention places paths under.
    pub(crate) fn root(&self) -> &Prefix {
        &self.root
    }

    /// Returns `<root>/<rest>`, or `rest` for the empty root.
    fn under_root(&self, rest: &str) -> String {
        match self.root.is_empty() {
            true => rest.to_owned(),
            false => format!("{}/{rest}", self.root),
        }
    }

    /// Splits a path of this convention into the publisher and what follows it.
    ///
    /// Returns `None` for a path elsewhere, one whose publisher segment is not
    /// an endpoint id in its canonical hex spelling, or one with nothing after
    /// the publisher.
    fn peer_and_name<'a>(&self, path: &'a Path) -> Option<(EndpointId, &'a str)> {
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

    /// Returns the ticket of `peer`'s broadcast `name`.
    ///
    /// Does not check that anything is published there.
    ///
    /// # Errors
    ///
    /// Fails as [`path_for`](PathConvention::path_for) does.
    pub fn ticket_for(&self, peer: EndpointId, name: &str) -> Result<BroadcastTicket, Error> {
        Ok(BroadcastTicket::at(peer, self.path_for(peer, name)?))
    }
}

impl PathConvention for LivePaths {
    /// Returns `<root>/<publisher>/<name>`.
    ///
    /// Fails with [`Error::InvalidName`] if `name` is empty or holds a `/`,
    /// and with [`Error::InvalidPath`] if it makes no valid path.
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
        check_name(name)?;
        let path = self.under_root(&format!("{publisher}/{name}"));
        let invalid = || e!(Error::InvalidPath { path: path.clone() });
        path.parse::<Prefix>().map_err(|_| invalid())?;
        Path::new(&path).map_err(|_| invalid())
    }
}

impl PathOwnership<EndpointId> for LivePaths {
    /// Returns the root, which covers every path of the convention.
    fn domain(&self) -> Prefixes {
        Prefixes::from(self.root.clone())
    }

    /// Returns `<root>/<peer>`, which covers every path beneath it.
    fn owned_paths(&self, peer: &EndpointId, within: &Prefixes) -> Prefixes {
        let prefix: Prefix = self
            .under_root(&peer.to_string())
            .parse()
            .expect("the root and an endpoint id make a valid prefix");
        Prefixes::from(prefix).intersect(within)
    }

    /// Returns the peer whose id follows the root, for a path below `<root>/<peer>`.
    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        let path = Path::new(path).ok()?;
        self.peer_and_name(&path).map(|(peer, _)| peer)
    }
}

/// An ownership rule for an area of peer group roots, such as every room under `rooms`.
///
/// Every `<prefix>/<group>` beneath the prefix is the root of a
/// [peer group](crate::peer_group), such as `rooms/abc`, and
/// `<prefix>/<group>/<id>/...` belongs to the peer `<id>`. The prefix is the
/// rule's domain, so inside it a peer may publish only at its own paths.
///
/// A grant cannot name every root, so
/// [`owned_paths`](PathOwnership::owned_paths) lists none. A peer owns paths
/// here only beneath a grant that names a root:
/// [`owned_paths`](PathOwnership::owned_paths) cuts a granted
/// `rooms/abc` to `rooms/abc/<peer>`.
///
/// A media relay that admits room members, such as `iroh-live-relay`, uses
/// this rule. A node with this rule hosts no peer group beneath its prefix.
///
/// # Examples
///
/// ```
/// use iroh_live_node::{PathOwnership, PeerGroupRoots, moq_net::Prefixes};
///
/// let rooms = PeerGroupRoots::new("rooms".parse()?);
/// let peer = iroh::SecretKey::generate().public();
/// let room: Prefixes = ["rooms/abc".parse()?].into_iter().collect();
/// let own = rooms.owned_paths(&peer, &room);
/// assert!(own.matches(&format!("rooms/abc/{peer}/cam")));
/// assert_eq!(rooms.owner_of(&format!("rooms/abc/{peer}/cam")), Some(peer));
/// assert!(rooms.owned_paths(&peer, &Prefixes::all()).is_empty());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PeerGroupRoots {
    prefix: Prefix,
}

impl PeerGroupRoots {
    /// Creates the rule for the peer group roots directly beneath `prefix`.
    #[must_use]
    pub fn new(prefix: Prefix) -> Self {
        Self { prefix }
    }

    /// Returns the convention of the root at or above `path`.
    ///
    /// Returns `None` outside the area, and for the prefix itself.
    fn root_of(&self, path: &str) -> Option<LivePaths> {
        let rest = match self.prefix.is_empty() {
            true => path,
            false => path.strip_prefix(self.prefix.as_str())?.strip_prefix('/')?,
        };
        let group = rest.split('/').next().filter(|group| !group.is_empty())?;
        let root = match self.prefix.is_empty() {
            true => group.to_owned(),
            false => format!("{}/{group}", self.prefix),
        };
        Some(LivePaths::with_root(root.parse().ok()?))
    }
}

impl PathOwnership<EndpointId> for PeerGroupRoots {
    /// Returns the prefix, which covers every root.
    fn domain(&self) -> Prefixes {
        Prefixes::from(self.prefix.clone())
    }

    /// Returns `<root>/<peer>` for each prefix of `within` at or beneath a root, cut to that prefix.
    fn owned_paths(&self, peer: &EndpointId, within: &Prefixes) -> Prefixes {
        within
            .iter()
            .filter_map(|prefix| {
                let own: Prefix = self
                    .root_of(prefix.as_str())?
                    .under_root(&peer.to_string())
                    .parse()
                    .ok()?;
                Some(Prefixes::from(prefix.clone()).intersect(&Prefixes::from(own)))
            })
            .flatten()
            .collect()
    }

    /// Returns the peer whose id follows the root, for a path below `<root>/<peer>`.
    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        let path = Path::new(path).ok()?;
        self.root_of(path.as_str())?.owner_of(path.as_str())
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    fn prefix(text: &str) -> Prefix {
        text.parse().expect("a prefix")
    }

    #[test]
    fn path_for_and_peer_and_name_invert() {
        let live_paths = LivePaths::default();
        let peer = id();
        for name in ["cam", "call"] {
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

    #[test]
    fn a_root_of_several_segments_round_trips() {
        let live_paths = LivePaths::with_root(prefix("fleet/eu"));
        let (peer, other) = (id(), id());
        let path = live_paths.path_for(peer, "cam").expect("a path");
        assert_eq!(path.as_str(), format!("fleet/eu/{peer}/cam"));
        assert_eq!(live_paths.owner_of(path.as_str()), Some(peer));
        assert!(
            live_paths
                .owned_paths(&peer, &Prefixes::all())
                .matches(path.as_str())
        );
        assert!(
            !live_paths
                .owned_paths(&other, &Prefixes::all())
                .matches(path.as_str())
        );
        let shallow = Path::new(&format!("fleet/{peer}/cam")).expect("a path");
        assert_eq!(live_paths.owner_of(shallow.as_str()), None);
    }

    #[test]
    fn the_empty_root_puts_the_publisher_first() {
        let live_paths = LivePaths::with_root(Prefix::all());
        let peer = id();
        let path = live_paths.path_for(peer, "cam").expect("a path");
        assert_eq!(path.as_str(), format!("{peer}/cam"));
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
    fn the_live_paths_own_what_they_give() {
        let live_paths = LivePaths::default();
        let (peer, other) = (id(), id());
        let owned = live_paths.owned_paths(&peer, &Prefixes::all());
        for path in [
            format!("live/{peer}/cam"),
            format!("live/{peer}/cam/hd"),
            format!("live/{peer}/{other}/cam"),
        ] {
            assert!(owned.matches(&path), "{path}");
            assert_eq!(live_paths.owner_of(&path), Some(peer), "{path}");
            assert!(
                !live_paths
                    .owned_paths(&other, &Prefixes::all())
                    .matches(&path),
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

    fn prefixes(list: &[&str]) -> Prefixes {
        list.iter().map(|text| prefix(text)).collect()
    }

    /// Each root beneath the area keeps a peer to `<root>/<peer>`, given only beneath a grant that names the root.
    #[test]
    fn peer_group_roots_own_a_member_path_under_each_root() {
        let rooms = PeerGroupRoots::new(prefix("rooms"));
        let (peer, other) = (id(), id());
        assert!(rooms.owned_paths(&peer, &Prefixes::all()).is_empty());
        assert_eq!(
            rooms.owned_paths(&peer, &prefixes(&["rooms/abc", "rooms/xyz/sub", "studio"])),
            prefixes(&[&format!("rooms/abc/{peer}")]),
        );
        assert_eq!(
            rooms.owned_paths(&peer, &prefixes(&[&format!("rooms/abc/{peer}/cam")])),
            prefixes(&[&format!("rooms/abc/{peer}/cam")]),
        );
        for within in ["", "rooms", "roomsx/abc", &format!("rooms/abc/{other}")] {
            let own = rooms.owned_paths(&peer, &prefixes(&[within]));
            assert!(own.is_empty(), "{within:?}: {own:?}");
        }
        for path in [
            format!("rooms/abc/{peer}/cam"),
            format!("rooms/abc/{peer}/cam/hd"),
        ] {
            assert_eq!(rooms.owner_of(&path), Some(peer), "{path}");
        }
        for path in [
            format!("rooms/abc/{peer}"),
            format!("rooms/{peer}/cam"),
            format!("rooms/abc/def/{peer}/cam"),
            format!("/rooms//abc/{peer}/cam"),
            format!("live/{peer}/cam"),
        ] {
            assert_eq!(rooms.owner_of(&path), None, "{path}");
        }
        // The agreement the trait asks for: what a peer gets, its owner_of names it.
        for own in rooms.owned_paths(&peer, &prefixes(&["rooms/abc"])).iter() {
            assert_eq!(rooms.owner_of(&format!("{own}/cam")), Some(peer));
        }
    }

    /// An empty prefix makes every first segment a root.
    #[test]
    fn peer_group_roots_at_the_empty_prefix_take_the_first_segment() {
        let rule = PeerGroupRoots::new(Prefix::all());
        let peer = id();
        assert_eq!(
            rule.owned_paths(&peer, &prefixes(&["party"])),
            prefixes(&[&format!("party/{peer}")]),
        );
        assert!(rule.owned_paths(&peer, &Prefixes::all()).is_empty());
        assert_eq!(rule.owner_of(&format!("party/{peer}/cam")), Some(peer));
    }

    #[test]
    fn names_that_make_no_path_fail() {
        let live_paths = LivePaths::default();
        let peer = id();
        for name in ["", "cam/hd", "a//b", "/a", "a/"] {
            let err = live_paths.path_for(peer, name).expect_err(name);
            assert!(matches!(err, Error::InvalidName { .. }), "{name}: {err:#}");
            assert!(live_paths.ticket_for(peer, name).is_err(), "{name}");
        }
        let err = live_paths.path_for(peer, "*").expect_err("a wildcard");
        assert!(matches!(err, Error::InvalidPath { .. }), "{err:#}");
    }

    #[test]
    fn a_ticket_round_trips_a_name_with_reserved_characters() {
        let live_paths = LivePaths::default();
        let peer = id();
        for name in ["my cam", "a?b=c#d", "x%20y", "caf\u{e9}", "a+b&c", "~"] {
            let ticket = live_paths.ticket_for(peer, name).expect(name);
            let text = ticket.to_string();
            assert!(text.is_ascii(), "{text}");
            let parsed: BroadcastTicket = text.parse().expect(&text);
            assert_eq!(parsed, ticket, "{name}");
            assert_eq!(parsed.publisher(), peer);
            assert_eq!(
                live_paths.peer_and_name(parsed.path()),
                Some((peer, name)),
                "{name}"
            );
        }
    }
}
