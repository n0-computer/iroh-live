//! Path conventions: where a publisher's named broadcasts go.
//!
//! The node takes any path. A [`PathConvention`] turns a publisher and a
//! name into a path, and as a [`PathOwnership`] rule it says which peer owns
//! a path. [`LivePaths`], the `<root>/<peer>/<name>` convention, is what a
//! node uses unless [`NodeConfig::with_paths`] sets another.
//!
//! Room paths (`rooms/...`) belong to `iroh-live-rooms`.

use iroh::EndpointId;
use moq_ext_access::PathOwnership;
use moq_net::{Path, Prefix, Prefixes};
use n0_error::e;

use crate::{BroadcastTicket, Error, publish::check_name};

/// Where a publisher's named broadcasts go, and which peer owns them.
///
/// [`LivePaths`] (`<root>/<publisher>/<name>`) implements it, and an
/// application implements it for a convention of its own. As a
/// [`PathOwnership`] rule the convention tells the node who owns a path.
/// Paths that no peer owns, such as a token space that names an account,
/// are published one by one with [`Node::publish_at`](crate::Node::publish_at).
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
///     fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
///         Prefixes::from(format!("stage/{peer}").parse::<Prefix>().expect("a prefix"))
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
/// `(LivePaths::default(), Reserved(area))` names broadcasts like the live
/// paths and lets no peer own a path in `area`, which keeps ticket claims
/// out of it.
impl<A: PathConvention, B: PathOwnership<EndpointId>> PathConvention for (A, B) {
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
        self.0.path_for(publisher, name)
    }
}

/// The root of the live paths unless one is given.
const DEFAULT_ROOT: &str = "live";

/// The `<root>/<publisher>/<name>` convention, with the root `live` by default.
///
/// A peer owns `<root>/<its id>` and every path beneath it. Two peers with
/// different roots do not find each other's broadcasts, since each looks for
/// the other's under its own root.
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
    /// Fails like [`path_for`](PathConvention::path_for).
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
        let invalid = || {
            e!(Error::InvalidPath {
                path: name.to_owned()
            })
        };
        let path = self.under_root(&format!("{publisher}/{name}"));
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
    fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
        let prefix: Prefix = self
            .under_root(&peer.to_string())
            .parse()
            .expect("the root and an endpoint id make a valid prefix");
        Prefixes::from(prefix)
    }

    /// Returns the peer whose id follows the root, for a path below `<root>/<peer>`.
    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        let path = Path::new(path).ok()?;
        self.peer_and_name(&path).map(|(peer, _)| peer)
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

    /// A root of two segments names, parses and owns the same paths.
    #[test]
    fn a_root_of_several_segments_round_trips() {
        let live_paths = LivePaths::with_root(prefix("fleet/eu"));
        let (peer, other) = (id(), id());
        let path = live_paths.path_for(peer, "cam").expect("a path");
        assert_eq!(path.as_str(), format!("fleet/eu/{peer}/cam"));
        assert_eq!(live_paths.owner_of(path.as_str()), Some(peer));
        assert!(live_paths.owned_paths(&peer).matches(path.as_str()));
        assert!(!live_paths.owned_paths(&other).matches(path.as_str()));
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

    /// A peer owns every path below `live/<peer>`, one that names a second id included.
    #[test]
    fn the_live_paths_own_what_they_give() {
        let live_paths = LivePaths::default();
        let (peer, other) = (id(), id());
        let owned = live_paths.owned_paths(&peer);
        for path in [
            format!("live/{peer}/cam"),
            format!("live/{peer}/cam/hd"),
            format!("live/{peer}/{other}/cam"),
        ] {
            assert!(owned.matches(&path), "{path}");
            assert_eq!(live_paths.owner_of(&path), Some(peer), "{path}");
            assert!(!live_paths.owned_paths(&other).matches(&path), "{path}");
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
            assert_eq!(parsed.peer(), peer);
            assert_eq!(
                live_paths.peer_and_name(parsed.path()),
                Some((peer, name)),
                "{name}"
            );
        }
    }
}
