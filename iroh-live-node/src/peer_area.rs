//! Peer areas: prefixes whose next segment names a peer, who alone publishes beneath it.

use std::{fmt, str::FromStr};

use iroh::EndpointId;
use moq_net::{Path, Prefix, Prefixes, path::parts};
use n0_error::e;

use crate::{BroadcastTicket, Error, publish::check_name};

/// The prefix of the default peer area and the default home area.
pub(crate) const LIVE: &str = "live";

/// The end of a declaration's text without groups.
const PEER: &str = "/{peer}";

/// The end of a declaration's text with groups.
const GROUP_PEER: &str = "/{group}/{peer}";

/// A peer area declaration: a prefix whose next segment is a peer's endpoint id.
///
/// `live/{peer}` declares the *ungrouped peer area* `live`, where
/// `live/<id>/...` is the *spot* of the peer `<id>`. A declaration per group,
/// `rooms/{group}/{peer}`, declares a peer area for each group beneath its
/// prefix, such as `rooms/abc`, where `rooms/abc/<id>/...` is the spot of
/// `<id>`. Inside a peer area a peer publishes only at its spot. A value names
/// a declaration, not an area. It parses from the text above and displays as
/// it. The default is `live/{peer}`.
///
/// # Examples
///
/// ```
/// use iroh_live_node::PeerArea;
///
/// let studio: PeerArea = "studio/a/{peer}".parse()?;
/// let peer = iroh::SecretKey::generate().public();
/// assert_eq!(
///     studio.path_for(peer, "monitor")?.as_str(),
///     format!("studio/a/{peer}/monitor")
/// );
/// let rooms = PeerArea::per_group("rooms".parse()?);
/// assert_eq!(rooms.to_string(), "rooms/{group}/{peer}");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PeerArea {
    prefix: Prefix,
    per_group: bool,
}

impl Default for PeerArea {
    /// Returns `live/{peer}`.
    fn default() -> Self {
        Self::new(LIVE.parse().expect("a valid prefix"))
    }
}

impl PeerArea {
    /// Returns the declaration `<prefix>/{peer}`.
    #[must_use]
    pub fn new(prefix: Prefix) -> Self {
        Self {
            prefix,
            per_group: false,
        }
    }

    /// Returns the declaration `<prefix>/{group}/{peer}`, a peer area for each group beneath `prefix`.
    #[must_use]
    pub fn per_group(prefix: Prefix) -> Self {
        Self {
            prefix,
            per_group: true,
        }
    }

    /// Returns the prefix the declaration starts with, such as `rooms`.
    #[must_use]
    pub fn prefix(&self) -> &Prefix {
        &self.prefix
    }

    /// Returns `<prefix>/<peer>/<name>`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] if `name` is empty or holds a `/`,
    /// with [`Error::InvalidPath`] if it makes no valid path, and with
    /// [`Error::InvalidPeerArea`] for a declaration per group, which names no
    /// single area.
    pub fn path_for(&self, peer: EndpointId, name: &str) -> Result<Path, Error> {
        if self.per_group {
            return Err(e!(Error::InvalidPeerArea {
                area: self.to_string(),
                reason: "a declaration per group names no single area",
            }));
        }
        spot_path(self.prefix.as_str(), peer, name)
    }

    /// Returns the ticket of `peer`'s broadcast `name`, without checking that anything is published there.
    ///
    /// # Errors
    ///
    /// Fails as [`path_for`](Self::path_for) does.
    pub fn ticket_for(&self, peer: EndpointId, name: &str) -> Result<BroadcastTicket, Error> {
        Ok(BroadcastTicket::at(peer, self.path_for(peer, name)?))
    }

    /// Returns how many segments a path takes beneath the prefix: a group, if any, an id and a name.
    fn depth(&self) -> usize {
        usize::from(self.per_group) + 2
    }
}

impl FromStr for PeerArea {
    type Err = Error;

    /// Parses `<prefix>/{peer}` or `<prefix>/{group}/{peer}`, with a prefix of at least one segment.
    fn from_str(text: &str) -> Result<Self, Error> {
        let invalid = |reason| {
            e!(Error::InvalidPeerArea {
                area: text.to_owned(),
                reason
            })
        };
        let (prefix, per_group) = match (text.strip_suffix(GROUP_PEER), text.strip_suffix(PEER)) {
            (Some(prefix), _) => (prefix, true),
            (None, Some(prefix)) => (prefix, false),
            (None, None) => {
                return Err(invalid(
                    "a declaration is <prefix>/{peer} or <prefix>/{group}/{peer}",
                ));
            }
        };
        if prefix.contains(['{', '}']) {
            return Err(invalid("the prefix holds a brace"));
        }
        let prefix: Prefix = prefix
            .parse()
            .map_err(|_| invalid("the prefix is not a valid prefix"))?;
        if prefix.is_empty() {
            return Err(invalid("the prefix is empty"));
        }
        Ok(Self { prefix, per_group })
    }
}

impl fmt::Display for PeerArea {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let end = if self.per_group { GROUP_PEER } else { PEER };
        write!(f, "{}{end}", self.prefix)
    }
}

/// The peer area declarations of a node or a media relay, and its reserved prefixes.
///
/// Inside a peer area a peer publishes only at its spot, whatever its grant
/// says, and a grant above a peer area is refused. A *reserved prefix* is a
/// prefix in which no peer has a spot. Nodes and media relays hold the same
/// type, and a node that trusts a media relay with a peer area needs a media
/// relay that declares it too. The default declares `live/{peer}`.
///
/// # Examples
///
/// ```
/// use iroh_live_node::{PeerArea, PeerAreas, moq_net::Prefixes};
///
/// let areas = PeerAreas::default()
///     .with_area("rooms/{group}/{peer}".parse()?)?
///     .with_reserved("admin".parse()?)?;
/// let (alice, bob) = (
///     iroh::SecretKey::generate().public(),
///     iroh::SecretKey::generate().public(),
/// );
/// assert_eq!(
///     areas.owner_of(&format!("rooms/abc/{alice}/cam")),
///     Some(alice)
/// );
/// // A grant of `live` and of another peer's spot keeps Alice's spot alone.
/// let granted: Prefixes = ["live".parse()?, format!("rooms/abc/{bob}").parse()?]
///     .into_iter()
///     .collect();
/// let kept = areas.cut_publish(Some(&alice), &granted)?;
/// assert!(kept.matches(&format!("live/{alice}/cam")));
/// assert!(!kept.matches(&format!("rooms/abc/{bob}/cam")));
/// // A grant above a peer area is refused.
/// assert!(areas.cut_publish(Some(&alice), &Prefixes::all()).is_err());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerAreas {
    areas: Vec<PeerArea>,
    reserved: Vec<Prefix>,
}

impl Default for PeerAreas {
    /// Returns the declaration `live/{peer}`.
    fn default() -> Self {
        Self {
            areas: vec![PeerArea::default()],
            reserved: Vec::new(),
        }
    }
}

/// Where a path or a prefix lies among the declarations of a [`PeerAreas`].
#[derive(Debug)]
enum Place<'a> {
    /// Neither in nor above a declaration.
    Outside,
    /// Above a declaration, or at the prefix of a declaration per group.
    Above(Declaration<'a>),
    /// At or inside a reserved prefix.
    Reserved,
    /// At or inside the peer area at `root`, such as `live` or `rooms/abc`.
    Area {
        root: String,
        grouped: bool,
        /// The segment after the root, which names the spot, if the path goes on.
        spot: Option<&'a str>,
        /// Whether the path goes on beneath the spot.
        named: bool,
    },
}

/// A declaration a prefix lies above, for an error.
#[derive(Debug)]
enum Declaration<'a> {
    Area(&'a PeerArea),
    Reserved(&'a Prefix),
}

impl fmt::Display for Declaration<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Area(area) => write!(f, "the peer area {area}"),
            Self::Reserved(prefix) => write!(f, "the reserved prefix {prefix}"),
        }
    }
}

impl PeerAreas {
    /// Returns peer areas with no declaration at all.
    #[must_use]
    pub fn new() -> Self {
        Self {
            areas: Vec::new(),
            reserved: Vec::new(),
        }
    }

    /// Returns these peer areas with `area` declared, unchanged if it is declared already.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::PeerAreaOverlap`] when `area` overlaps another
    /// declaration or a reserved prefix, and with [`Error::InvalidPeerArea`]
    /// when its prefix is empty or leaves no room for a group, an id and a name.
    pub fn with_area(mut self, area: PeerArea) -> Result<Self, Error> {
        if self.areas.contains(&area) {
            return Ok(self);
        }
        self.check_new(&area.prefix, area.depth(), &area.to_string())?;
        self.areas.push(area);
        Ok(self)
    }

    /// Returns these peer areas with `prefix` reserved: no peer publishes beneath it.
    ///
    /// # Errors
    ///
    /// Fails as [`with_area`](Self::with_area) does.
    pub fn with_reserved(mut self, prefix: Prefix) -> Result<Self, Error> {
        if self.reserved.contains(&prefix) {
            return Ok(self);
        }
        self.check_new(&prefix, 0, prefix.as_str())?;
        self.reserved.push(prefix);
        Ok(self)
    }

    /// Fails if a declaration at `prefix`, with `depth` segments beneath it, cannot join these.
    fn check_new(&self, prefix: &Prefix, depth: usize, area: &str) -> Result<(), Error> {
        let invalid = |reason| {
            e!(Error::InvalidPeerArea {
                area: area.to_owned(),
                reason
            })
        };
        if prefix.is_empty() {
            return Err(invalid("the prefix is empty"));
        }
        if segments(prefix.as_str()).count() + depth > Path::MAX_PARTS {
            return Err(invalid(
                "the prefix leaves no room for a group, an id and a name",
            ));
        }
        let declared = self.areas.iter().map(|area| &area.prefix);
        if let Some(other) = declared
            .chain(&self.reserved)
            .find(|other| other.overlaps(prefix.as_str()))
        {
            return Err(e!(Error::PeerAreaOverlap {
                prefix: prefix.clone(),
                other: other.clone()
            }));
        }
        Ok(())
    }

    /// Returns the declarations.
    pub fn iter(&self) -> impl Iterator<Item = &PeerArea> {
        self.areas.iter()
    }

    /// Reports whether `area` is declared.
    #[must_use]
    pub fn declares(&self, area: &PeerArea) -> bool {
        self.areas.contains(area)
    }

    /// Returns the peer whose spot holds `path`, in any peer area, if any.
    ///
    /// A spot holds its own path too, such as `live/<id>`, since a grant of
    /// the spot lets its owner publish there. A segment that is not an
    /// endpoint id in its canonical spelling names no owner.
    #[must_use]
    pub fn owner_of(&self, path: &str) -> Option<EndpointId> {
        match self.place(path) {
            Place::Area {
                spot: Some(spot), ..
            } => canonical_id(spot),
            _ => None,
        }
    }

    /// Reports whether `path` lies in `peer`'s spot in an ungrouped peer area.
    ///
    /// It never holds in a group's peer area, whose member lists only a node
    /// keeps, nor in a reserved prefix.
    #[must_use]
    pub fn owns_ungrouped_spot(&self, peer: &EndpointId, path: &str) -> bool {
        match self.place(path) {
            Place::Area {
                grouped: false,
                spot: Some(spot),
                named: true,
                ..
            } => canonical_id(spot).as_ref() == Some(peer),
            _ => false,
        }
    }

    /// Returns `peer`'s spots in the ungrouped peer areas, such as `live/<peer>`.
    #[must_use]
    pub fn ungrouped_spots(&self, peer: &EndpointId) -> Prefixes {
        self.areas
            .iter()
            .filter(|area| !area.per_group)
            .map(|area| spot(area.prefix.as_str(), peer))
            .collect()
    }

    /// Returns what `publish` lets `peer` publish: each prefix at or inside a peer area cut to the peer's spot there.
    ///
    /// A prefix at an area's root, such as `live` or `rooms/abc`, keeps the
    /// peer's spot there, a prefix inside the peer's spot stays as it is, and
    /// a prefix inside another peer's spot or a reserved prefix keeps
    /// nothing. A prefix outside every declaration stays as it is. `None`
    /// stands for an unidentified client, which has no spot. Membership is
    /// not this type's concern: a node cuts further where a peer group lives.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::GrantAbovePeerArea`] for a prefix above a peer area or a reserved prefix.
    pub fn cut_publish(
        &self,
        peer: Option<&EndpointId>,
        publish: &Prefixes,
    ) -> Result<Prefixes, Error> {
        let mut kept = Prefixes::new();
        for prefix in publish.iter() {
            match self.place(prefix.as_str()) {
                Place::Outside => {
                    kept.insert(prefix.clone());
                }
                Place::Above(declaration) => {
                    return Err(e!(Error::GrantAbovePeerArea {
                        prefix: prefix.clone(),
                        declaration: declaration.to_string()
                    }));
                }
                Place::Reserved => {}
                Place::Area {
                    root, spot: None, ..
                } => {
                    if let Some(peer) = peer {
                        kept.insert(self::spot(&root, peer));
                    }
                }
                Place::Area {
                    spot: Some(spot), ..
                } => {
                    if peer.is_some_and(|peer| canonical_id(spot).as_ref() == Some(peer)) {
                        kept.insert(prefix.clone());
                    }
                }
            }
        }
        Ok(kept)
    }

    /// Reports whether `path` lies neither in nor above a declaration, such as `spaces/board`.
    pub(crate) fn is_outside(&self, path: &str) -> bool {
        matches!(self.place(path), Place::Outside)
    }

    /// Reports whether `path` lies at or inside a group's peer area, such as `rooms/abc`.
    pub(crate) fn in_group_area(&self, path: &str) -> bool {
        matches!(self.place(path), Place::Area { grouped: true, .. })
    }

    /// Reports whether `path` is the root of a group's peer area, such as `rooms/abc`.
    pub(crate) fn is_group_root(&self, path: &str) -> bool {
        matches!(
            self.place(path),
            Place::Area {
                grouped: true,
                spot: None,
                ..
            }
        )
    }

    /// Returns `peer`'s spot in the group's peer area at `root`.
    pub(crate) fn spot(&self, peer: &EndpointId, root: &Path) -> Prefix {
        spot(root.as_str(), peer)
    }

    /// Reports whether a read whose publisher is `peer` may let it publish `path`.
    ///
    /// A claim holds in `peer`'s own spot in any peer area, and where `path`
    /// lies neither in nor above a declaration. It never holds above a peer
    /// area, in a reserved prefix, or in another peer's spot. A claim covers
    /// the paths beneath it too.
    pub(crate) fn may_claim(&self, peer: &EndpointId, path: &str) -> bool {
        match self.place(path) {
            Place::Outside => true,
            Place::Area {
                spot: Some(spot), ..
            } => canonical_id(spot).as_ref() == Some(peer),
            Place::Above(_) | Place::Reserved | Place::Area { spot: None, .. } => false,
        }
    }

    /// Fails if a media relay cannot be trusted for `prefix` beside these declarations.
    ///
    /// A prefix above a declaration's prefix would trust the media relay for
    /// the areas beneath without saying so. Inside an ungrouped peer area or
    /// a reserved prefix, a link's announcements are kept out by whole
    /// subtrees, so the media relay can only be trusted for all of it.
    pub(crate) fn check_trust(&self, prefix: &Prefix) -> Result<(), Error> {
        let trusted: Vec<&str> = segments(prefix.as_str()).collect();
        let declared = self
            .areas
            .iter()
            .map(|area| (&area.prefix, !area.per_group, Declaration::Area(area)))
            .chain(
                self.reserved
                    .iter()
                    .map(|prefix| (prefix, true, Declaration::Reserved(prefix))),
            );
        for (declared, whole, declaration) in declared {
            let declared: Vec<&str> = segments(declared.as_str()).collect();
            let above = trusted.len() < declared.len() && declared.starts_with(&trusted);
            let inside = trusted.len() > declared.len() && trusted.starts_with(&declared);
            if above || (whole && inside) {
                return Err(e!(Error::InvalidTrustedPrefix {
                    prefix: prefix.clone(),
                    declaration: declaration.to_string()
                }));
            }
        }
        Ok(())
    }

    /// Returns the ungrouped peer areas and reserved prefixes that `trusted` leaves out.
    pub(crate) fn exclusions(&self, trusted: &Prefixes) -> Vec<Prefix> {
        let ungrouped = self.areas.iter().filter(|area| !area.per_group);
        ungrouped
            .map(|area| &area.prefix)
            .chain(&self.reserved)
            .filter(|prefix| !trusted.matches(prefix.as_str()))
            .cloned()
            .collect()
    }

    /// Returns where `text`, a path or a prefix, lies among the declarations.
    ///
    /// Declarations never overlap, so a text lies in at most one, and never
    /// in one and above another.
    fn place<'a>(&'a self, text: &'a str) -> Place<'a> {
        let at: Vec<&str> = segments(text).collect();
        for reserved in &self.reserved {
            let declared: Vec<&str> = segments(reserved.as_str()).collect();
            if at.len() < declared.len() && declared.starts_with(&at) {
                return Place::Above(Declaration::Reserved(reserved));
            }
            if at.starts_with(&declared) {
                return Place::Reserved;
            }
        }
        for area in &self.areas {
            let declared: Vec<&str> = segments(area.prefix.as_str()).collect();
            if declared.starts_with(&at) && (at.len() < declared.len() || area.per_group) {
                return Place::Above(Declaration::Area(area));
            }
            if !at.starts_with(&declared) {
                continue;
            }
            let depth = declared.len() + usize::from(area.per_group);
            return Place::Area {
                root: at[..depth].join("/"),
                grouped: area.per_group,
                spot: at.get(depth).copied(),
                named: at.len() > depth + 1,
            };
        }
        Place::Outside
    }
}

/// Returns the segments of `text`, a path or a prefix, with empty ones dropped as a broadcast path drops them.
fn segments(text: &str) -> impl Iterator<Item = &str> {
    parts(text).filter(|segment| !segment.is_empty())
}

/// Returns the endpoint id `segment` spells, if it spells one canonically.
fn canonical_id(segment: &str) -> Option<EndpointId> {
    let id: EndpointId = segment.parse().ok()?;
    (id.to_string() == segment).then_some(id)
}

/// Returns `peer`'s spot beneath `root`, `<root>/<peer>`.
fn spot(root: &str, peer: &EndpointId) -> Prefix {
    format!("{root}/{peer}")
        .parse()
        .expect("a declared root and an endpoint id make a valid prefix")
}

/// Returns `<root>/<peer>/<name>`, the path of `peer`'s broadcast `name` in the peer area at `root`.
pub(crate) fn spot_path(root: &str, peer: EndpointId, name: &str) -> Result<Path, Error> {
    check_name(name)?;
    let path = match root.is_empty() {
        true => format!("{peer}/{name}"),
        false => format!("{root}/{peer}/{name}"),
    };
    let invalid = || e!(Error::InvalidPath { path: path.clone() });
    path.parse::<Prefix>().map_err(|_| invalid())?;
    Path::new(&path).map_err(|_| invalid())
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

    fn prefixes(list: &[&str]) -> Prefixes {
        list.iter().map(|text| prefix(text)).collect()
    }

    /// `live/{peer}`, `rooms/{group}/{peer}`, `studio/a/{peer}` and the reserved `admin`.
    fn areas() -> PeerAreas {
        PeerAreas::default()
            .with_area(PeerArea::per_group(prefix("rooms")))
            .and_then(|areas| areas.with_area(PeerArea::new(prefix("studio/a"))))
            .and_then(|areas| areas.with_reserved(prefix("admin")))
            .expect("declarations apart")
    }

    #[test]
    fn a_declaration_parses_and_displays_as_its_pattern() {
        for text in ["live/{peer}", "rooms/{group}/{peer}", "studio/a/{peer}"] {
            let area: PeerArea = text.parse().expect(text);
            assert_eq!(area.to_string(), text);
        }
        assert_eq!(
            "rooms/{group}/{peer}"
                .parse::<PeerArea>()
                .expect("a pattern"),
            PeerArea::per_group(prefix("rooms"))
        );
        assert_eq!(PeerArea::default().to_string(), "live/{peer}");
    }

    #[test]
    fn a_pattern_outside_the_grammar_is_refused() {
        for text in [
            "",
            "live",
            "{peer}",
            "/{peer}",
            "/{group}/{peer}",
            "a/{peer}/{peer}",
            "a/{group}/b/{peer}",
            "{group}/a/{peer}",
            "a/{peer}/x",
            "a//b/{peer}",
            "a/*/{peer}",
        ] {
            let err = text.parse::<PeerArea>().expect_err(text);
            assert!(
                matches!(err, Error::InvalidPeerArea { .. }),
                "{text}: {err:#}"
            );
        }
    }

    #[test]
    fn an_identical_declaration_is_a_no_op() {
        let once = PeerAreas::default();
        let twice = once
            .clone()
            .with_area(PeerArea::default())
            .expect("identical");
        assert_eq!(once, twice);
        let reserved = areas().with_reserved(prefix("admin")).expect("identical");
        assert_eq!(reserved, areas());
    }

    #[test]
    fn overlapping_declarations_are_refused() {
        for area in [
            PeerArea::new(prefix("live/eu")),
            PeerArea::per_group(prefix("live")),
            PeerArea::new(prefix("rooms/abc")),
            PeerArea::new(prefix("studio")),
            PeerArea::new(prefix("admin/x")),
        ] {
            let err = areas().with_area(area.clone()).expect_err("overlaps");
            assert!(
                matches!(err, Error::PeerAreaOverlap { .. }),
                "{area}: {err:#}"
            );
        }
        let err = areas()
            .with_reserved(prefix("live"))
            .expect_err("reserved over an area");
        assert!(matches!(err, Error::PeerAreaOverlap { .. }), "{err:#}");
    }

    #[test]
    fn an_empty_or_too_deep_prefix_is_refused() {
        let empty = PeerAreas::new().with_area(PeerArea::new(Prefix::all()));
        assert!(
            matches!(empty, Err(Error::InvalidPeerArea { .. })),
            "{empty:?}"
        );
        let empty = PeerAreas::new().with_reserved(Prefix::all());
        assert!(
            matches!(empty, Err(Error::InvalidPeerArea { .. })),
            "{empty:?}"
        );
        let deep = |depth: usize| prefix(&vec!["x"; depth].join("/"));
        PeerAreas::new()
            .with_area(PeerArea::new(deep(Path::MAX_PARTS - 2)))
            .expect("room for an id and a name");
        let err = PeerAreas::new()
            .with_area(PeerArea::new(deep(Path::MAX_PARTS - 1)))
            .expect_err("no room for an id and a name");
        assert!(matches!(err, Error::InvalidPeerArea { .. }), "{err:#}");
        let err = PeerAreas::new()
            .with_area(PeerArea::per_group(deep(Path::MAX_PARTS - 2)))
            .expect_err("no room for a group, an id and a name");
        assert!(matches!(err, Error::InvalidPeerArea { .. }), "{err:#}");
    }

    /// A spot lies in the area that names its peer and nowhere else, for each kind of declaration.
    #[test]
    fn every_spot_lies_in_its_area() {
        let areas = areas();
        let (peer, other) = (id(), id());
        for (path, owner, ungrouped) in [
            (format!("live/{peer}/cam"), Some(peer), true),
            (format!("live/{peer}/cam/hd"), Some(peer), true),
            (format!("live/{peer}/{other}/cam"), Some(peer), true),
            (format!("studio/a/{peer}/monitor"), Some(peer), true),
            (format!("rooms/abc/{peer}/cam"), Some(peer), false),
            (format!("live/{peer}"), Some(peer), false),
            (format!("rooms/abc/{peer}"), Some(peer), false),
            ("live".to_owned(), None, false),
            ("live/x/cam".to_owned(), None, false),
            (format!("live/x/{peer}/cam"), None, false),
            (format!("rooms/{peer}/cam"), None, false),
            (format!("rooms/abc/def/{peer}/cam"), None, false),
            (format!("studio/{peer}/cam"), None, false),
            (format!("studio/a/b/{peer}/cam"), None, false),
            (format!("admin/{peer}/cam"), None, false),
            (format!("livestock/{peer}/cam"), None, false),
            (format!("fleet/{peer}/cam"), None, false),
        ] {
            assert_eq!(areas.owner_of(&path), owner, "{path}");
            assert_eq!(areas.owns_ungrouped_spot(&peer, &path), ungrouped, "{path}");
            assert!(!areas.owns_ungrouped_spot(&other, &path), "{path}");
        }
        assert_eq!(
            areas.ungrouped_spots(&peer),
            prefixes(&[&format!("live/{peer}"), &format!("studio/a/{peer}")])
        );
    }

    #[test]
    fn an_owner_needs_the_canonical_id() {
        let peer = id();
        let base32 = data_encoding::BASE32_NOPAD
            .encode(peer.as_bytes())
            .to_ascii_lowercase();
        let areas = PeerAreas::default();
        assert_eq!(areas.owner_of(&format!("live/{base32}/cam")), None);
        let granted = prefixes(&[&format!("live/{base32}")]);
        assert!(
            areas
                .cut_publish(Some(&peer), &granted)
                .expect("inside")
                .is_empty()
        );
    }

    /// A grant at an area's root keeps the holder's spot, and one inside keeps its part in the spot.
    #[test]
    fn a_grant_in_a_peer_area_keeps_the_holders_spot() {
        let areas = areas();
        let peer = id();
        let cut = |granted: &[&str], holder: Option<&EndpointId>| {
            areas
                .cut_publish(holder, &prefixes(granted))
                .expect("nothing above a peer area")
        };
        assert_eq!(
            cut(&["live", "rooms/abc", "studio/a"], Some(&peer)),
            prefixes(&[
                &format!("live/{peer}"),
                &format!("rooms/abc/{peer}"),
                &format!("studio/a/{peer}")
            ])
        );
        assert_eq!(
            cut(&[&format!("live/{peer}/cam")], Some(&peer)),
            prefixes(&[&format!("live/{peer}/cam")])
        );
        assert!(cut(&["live", "rooms/abc"], None).is_empty(), "unidentified");
        assert!(cut(&["admin", "admin/x", "live/x"], Some(&peer)).is_empty());
    }

    /// A grant of another peer's spot keeps nothing and leaves the rest of the grant whole.
    #[test]
    fn a_grant_of_another_peers_spot_keeps_nothing() {
        let areas = areas();
        let (peer, other) = (id(), id());
        let granted = prefixes(&[
            &format!("rooms/abc/{other}"),
            &format!("live/{other}/cam"),
            "studio/main",
            &format!("rooms/abc/{peer}"),
        ]);
        assert_eq!(
            areas
                .cut_publish(Some(&peer), &granted)
                .expect("nothing above"),
            prefixes(&["studio/main", &format!("rooms/abc/{peer}")])
        );
    }

    /// A grant above a peer area or a reserved prefix is refused, never cut.
    #[test]
    fn a_grant_above_a_peer_area_is_refused() {
        let areas = areas();
        let peer = id();
        for above in ["", "rooms", "studio"] {
            let granted = prefixes(&["elsewhere", above]);
            for holder in [Some(&peer), None] {
                let err = areas.cut_publish(holder, &granted).expect_err(above);
                assert!(
                    matches!(err, Error::GrantAbovePeerArea { .. }),
                    "{above}: {err:#}"
                );
            }
        }
        let reserved = PeerAreas::default()
            .with_reserved(prefix("admin/keys"))
            .expect("apart");
        let err = reserved
            .cut_publish(Some(&peer), &prefixes(&["admin"]))
            .expect_err("above a reserved prefix");
        assert!(matches!(err, Error::GrantAbovePeerArea { .. }), "{err:#}");
        assert_eq!(
            areas
                .cut_publish(Some(&peer), &prefixes(&["studio/main", "demo"]))
                .expect("beside the areas"),
            prefixes(&["studio/main", "demo"])
        );
    }

    #[test]
    fn a_claim_holds_in_the_own_spot_and_outside_the_areas_only() {
        let areas = areas();
        let (peer, other) = (id(), id());
        for path in [
            format!("live/{peer}/cam"),
            format!("rooms/abc/{peer}/cam"),
            "studio/main".to_owned(),
            "x".to_owned(),
        ] {
            assert!(areas.may_claim(&peer, &path), "{path}");
        }
        for path in [
            format!("live/{other}/cam"),
            format!("rooms/abc/{other}/cam"),
            "live/x/cam".to_owned(),
            "rooms/abc".to_owned(),
            "rooms".to_owned(),
            "studio".to_owned(),
            "admin/x".to_owned(),
            "live".to_owned(),
        ] {
            assert!(!areas.may_claim(&peer, &path), "{path}");
        }
    }

    #[test]
    fn only_a_root_beneath_a_declaration_per_group_is_a_group_root() {
        let areas = areas();
        let peer = id();
        assert!(areas.is_group_root("rooms/abc"));
        for root in [
            "rooms",
            "live",
            "party",
            "studio/a",
            &format!("rooms/abc/{peer}"),
        ] {
            assert!(!areas.is_group_root(root), "{root}");
        }
        assert!(areas.in_group_area(&format!("rooms/abc/{peer}/cam")));
        assert!(areas.in_group_area("rooms/abc/x"));
        assert!(!areas.in_group_area(&format!("live/{peer}/cam")));
        assert!(!areas.in_group_area("rooms"));
        for path in [
            "live",
            "live/x/cam",
            "rooms/abc",
            "studio/a/x",
            "rooms",
            "studio",
            "admin",
            "admin/x",
        ] {
            assert!(!areas.is_outside(path), "{path}");
        }
        for path in ["elsewhere", "studio/b", "administration"] {
            assert!(areas.is_outside(path), "{path}");
        }
    }

    #[test]
    fn a_trusted_prefix_above_a_declaration_or_inside_a_whole_area_is_refused() {
        let areas = areas();
        let peer = id();
        for trusted in [
            "",
            "studio",
            &format!("live/{peer}"),
            &format!("studio/a/{peer}"),
            "admin/x",
        ] {
            let err = areas.check_trust(&prefix(trusted)).expect_err(trusted);
            assert!(
                matches!(err, Error::InvalidTrustedPrefix { .. }),
                "{trusted}: {err:#}"
            );
        }
        for trusted in [
            "live",
            "rooms",
            "rooms/abc",
            &format!("rooms/abc/{peer}"),
            "studio/a",
            "studio/main",
            "admin",
        ] {
            areas.check_trust(&prefix(trusted)).expect(trusted);
        }
        assert_eq!(
            areas.exclusions(&prefixes(&["live"])),
            vec![prefix("studio/a"), prefix("admin")]
        );
    }

    #[test]
    fn names_that_make_no_path_fail() {
        let live = PeerArea::default();
        let peer = id();
        for name in ["", "cam/hd", "a//b", "/a", "a/"] {
            let err = live.path_for(peer, name).expect_err(name);
            assert!(matches!(err, Error::InvalidName { .. }), "{name}: {err:#}");
            assert!(live.ticket_for(peer, name).is_err(), "{name}");
        }
        let err = live.path_for(peer, "*").expect_err("a wildcard");
        assert!(matches!(err, Error::InvalidPath { .. }), "{err:#}");
        let err = PeerArea::per_group(prefix("rooms"))
            .path_for(peer, "cam")
            .expect_err("no single area");
        assert!(matches!(err, Error::InvalidPeerArea { .. }), "{err:#}");
    }

    #[test]
    fn a_ticket_round_trips_a_name_with_reserved_characters() {
        let live = PeerArea::default();
        let areas = PeerAreas::default();
        let peer = id();
        for name in ["my cam", "a?b=c#d", "x%20y", "caf\u{e9}", "a+b&c", "~"] {
            let ticket = live.ticket_for(peer, name).expect(name);
            let text = ticket.to_string();
            assert!(text.is_ascii(), "{text}");
            let parsed: BroadcastTicket = text.parse().expect(&text);
            assert_eq!(parsed, ticket, "{name}");
            assert_eq!(parsed.publisher(), peer);
            assert_eq!(areas.owner_of(parsed.path().as_str()), Some(peer), "{name}");
        }
    }
}
