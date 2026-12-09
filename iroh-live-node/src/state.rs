//! The node's bookkeeping: publications, links, and what each link may see.
//!
//! Everything here changes under one lock and never awaits, so `publish` and
//! `unpublish` are synchronous.
//!
//! Whenever a publication, an audience or the set of links changes, the state
//! works the grants out again and re-authorizes each link's session. What
//! links announce goes straight into the table, so the state only maps a
//! route's source back to its link (see [`State::link_for`]). The lock order
//! is on `Shared::state`.
//!
//! Of several sessions with one peer, only the oldest may announce into the
//! table (see [`State::is_standby`]).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Weak},
    time::SystemTime,
};

use iroh::EndpointId;
use moq_ext_access::{PeerGroupId, Viewer};
use moq_net::{NodeId, Path, Prefix, Prefixes, auth, origin};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watchable;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    Error, Grant, LinkId, LinkKind, LivePaths, PathOwnership,
    link::LatestSample,
    peer_group::PeerGroupInner,
    policy::Authorization,
    publish::{Audience, AudienceKind},
};

/// The node's publications and links.
#[derive(Debug, Default)]
pub(crate) struct State {
    next_id: u64,
    pub(crate) publications: BTreeMap<u64, PublicationEntry>,
    /// The paths of [`publications`](Self::publications), for `Node::publications`.
    pub(crate) published: Watchable<BTreeSet<Path>>,
    pub(crate) links: BTreeMap<LinkId, LinkEntry>,
    /// Set once the node shuts down. Nothing is added after that.
    pub(crate) closed: bool,
    /// The paths claims widened each peer's grant to, with how many claims hold each.
    claims: HashMap<EndpointId, BTreeMap<Path, usize>>,
    /// Counts the calls to `Node::reauthorize` and `Node::reauthorize_all`.
    ///
    /// A session whose first decision started before the count moved may
    /// carry rights from before the call, so it registers with nothing and
    /// is decided again.
    pub(crate) reauthorized: u64,
    /// The node's peer groups, by id.
    pub(crate) peer_groups: BTreeMap<PeerGroupId, PeerGroupEntry>,
}

/// One peer group, as the grants read it.
#[derive(derive_more::Debug)]
pub(crate) struct PeerGroupEntry {
    pub(crate) root: Path,
    /// Places a member's paths under the root: `<root>/<member>`.
    pub(crate) paths: Arc<LivePaths>,
    /// Counts the live handles, so `Node::peer_group` refuses a root whose peer group lives.
    #[debug(skip)]
    pub(crate) group: Weak<PeerGroupInner>,
    pub(crate) members: BTreeSet<EndpointId>,
    /// Whether every member may publish anywhere under the root.
    pub(crate) open_paths: bool,
}

impl PeerGroupEntry {
    /// Returns what `peer` may publish under the root: its own paths, all of it, or nothing.
    fn publish_of(&self, peer: &EndpointId) -> Prefixes {
        match (self.members.contains(peer), self.open_paths) {
            (false, _) => Prefixes::new(),
            (true, true) => self.paths.domain(),
            (true, false) => self.paths.owned_paths(peer),
        }
    }
}

/// A direct session's authorization, as the node applies it.
#[derive(Debug, Clone)]
pub(crate) struct Authorized {
    pub(crate) authorization: Authorization,
    /// The authorization's expiry on moq's wall clock.
    expires: Option<kio::clock::Wall>,
    /// Whether the authorization expired before a new decision replaced it.
    ///
    /// A lapsed authorization grants nothing, so an expired token loses its
    /// rights at expiry, not when a slow policy answers.
    lapsed: bool,
}

impl Authorized {
    /// Returns `authorization` as the node applies it from now on.
    pub(crate) fn new(authorization: Authorization) -> Self {
        let lapsed = authorization
            .expires
            .is_some_and(|expires| expires < SystemTime::now());
        // A time before 1970 has long passed.
        let expires = authorization.expires.map(|expires| {
            kio::clock::Wall::try_from(expires).unwrap_or(kio::clock::Wall::UNIX_EPOCH)
        });
        Self {
            lapsed,
            expires,
            authorization,
        }
    }
}

/// How many claimed paths may widen one peer's grant.
const MAX_CLAIMED_PATHS: usize = 64;

/// How many bytes of claimed paths may widen one peer's grant.
const MAX_CLAIMED_BYTES: usize = 16 * 1024;

/// Why a ticket path could not be claimed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClaimRefused {
    /// The node has shut down.
    Closed,
    /// The peer holds too many claimed paths.
    TooMany,
}

/// One publication.
#[derive(derive_more::Debug)]
pub(crate) struct PublicationEntry {
    pub(crate) path: Path,
    /// The broadcast in the route table, and its announcement.
    #[debug(skip)]
    pub(crate) publication: origin::Route,
    pub(crate) audience: AudienceKind,
    /// Follows a `Peers` audience's set.
    pub(crate) peers_task: Option<AbortOnDropHandle<()>>,
    /// Counts the audiences set so far.
    ///
    /// A `peers_task` writes only while it matches the generation it was
    /// started for, since aborting a task does not stop one that already
    /// waits on the lock.
    pub(crate) audience_generation: u64,
    /// Withdraws the publication once its broadcast ends.
    pub(crate) _closed_task: AbortOnDropHandle<()>,
    /// Cancelled when the entry goes, for [`Publication::withdrawn`](crate::Publication::withdrawn).
    pub(crate) withdrawn: CancellationToken,
}

impl Drop for PublicationEntry {
    fn drop(&mut self) {
        // Out of the table, for local readers too. The broadcast lives on for
        // whoever holds it, unannounced.
        self.publication.withdraw();
        self.withdrawn.cancel();
    }
}

/// One link: a direct session or a media relay.
#[derive(derive_more::Debug)]
pub(crate) struct LinkEntry {
    /// What the link is, with what only that kind of link has.
    pub(crate) role: LinkRole,
    /// The identity the link's routes are attributed to in the route table.
    pub(crate) hop: NodeId,
    /// The link's sessions' authorization, which moq enforces on them.
    #[debug(skip)]
    pub(crate) auth: auth::Handle,
    /// The latest reading of the link's connection monitor.
    #[debug(skip)]
    pub(crate) latest_sample: LatestSample,
}

/// What a link is: a session with a peer, or a media relay.
#[derive(Debug)]
pub(crate) enum LinkRole {
    /// A direct session with `peer`, which takes its rights from the policy.
    Direct {
        peer: EndpointId,
        /// Whether the peer dialed the session as a forwarder, which sees `Granted` publications only.
        forwarder: bool,
        /// What the policy decided for the session.
        ///
        /// `None` for a session that may do nothing: after a rejection, while
        /// it closes, and until a stale first decision is decided again.
        authorized: Option<Authorized>,
    },
    /// A media relay, trusted with every path it forwards.
    Relay {
        /// Whether the media relay's routes enter the route table.
        consume: bool,
    },
}

impl LinkEntry {
    /// Returns the kind of link this is.
    pub(crate) fn kind(&self) -> LinkKind {
        match self.role {
            LinkRole::Direct { .. } => LinkKind::Direct,
            LinkRole::Relay { .. } => LinkKind::Relay,
        }
    }

    /// Returns the peer of a direct link, or `None` for a media relay.
    fn peer(&self) -> Option<&EndpointId> {
        match &self.role {
            LinkRole::Direct { peer, .. } => Some(peer),
            LinkRole::Relay { .. } => None,
        }
    }

    /// Returns what the policy decided for a direct link's session.
    fn authorized(&self) -> Option<&Authorized> {
        match &self.role {
            LinkRole::Direct { authorized, .. } => authorized.as_ref(),
            LinkRole::Relay { .. } => None,
        }
    }

    /// Reports whether this is a media relay whose routes enter the route table.
    fn is_consuming_relay(&self) -> bool {
        matches!(self.role, LinkRole::Relay { consume: true })
    }
}

impl State {
    /// Allocates an id for a publication or a link.
    pub(crate) fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Adds a link and authorizes it for what it may see now.
    pub(crate) fn add_link(&mut self, id: LinkId, link: LinkEntry) {
        self.links.insert(id, link);
        self.authorize(id);
    }

    /// Removes a link.
    ///
    /// The next session with the same peer, if any, may announce from now on.
    pub(crate) fn remove_link(&mut self, id: LinkId) {
        let Some(link) = self.links.remove(&id) else {
            return;
        };
        let Some(peer) = link.peer() else {
            return;
        };
        // Removing a standby leaves the oldest session as it is.
        if let Some(next) = self.first_session_with(peer)
            && next > id
        {
            debug!(
                peer = %peer.fmt_short(),
                removed = %id,
                %next,
                "the next session with the peer takes over its routes",
            );
            self.authorize(next);
        }
    }

    /// Returns the oldest session with `peer`.
    fn first_session_with(&self, peer: &EndpointId) -> Option<LinkId> {
        self.links
            .iter()
            .find(|(_, link)| link.peer() == Some(peer))
            .map(|(id, _)| *id)
    }

    /// Reports whether link `id` is a session with a peer that an older session also serves.
    ///
    /// A simultaneous dial, or a dial racing an accept, leaves two sessions
    /// with one peer, and both would announce the peer's broadcasts.
    /// moq-lite-06 announcements name no instance, so each session mints its
    /// own, and when the second session's route ranks first moq takes it for
    /// the peer replacing the broadcast: track requests in flight on the first
    /// session fail as unroutable, and the broadcast its readers hold takes no
    /// new tracks. A standby therefore may announce nothing. Link ids grow, so
    /// the oldest session has the lowest id. It is the one `connect` hands
    /// out, and the next one takes over once it is removed.
    fn is_standby(&self, id: LinkId, peer: &EndpointId) -> bool {
        self.first_session_with(peer)
            .is_some_and(|first| first != id)
    }

    /// Adds a publication and re-authorizes every link for it.
    pub(crate) fn add_publication(&mut self, id: u64, publication: PublicationEntry) {
        self.publications.insert(id, publication);
        self.update_published();
        self.warn_hidden_parents(id);
        self.authorize_all();
    }

    /// Removes a publication, and re-authorizes every link without it.
    ///
    /// The path leaves the route table when the returned entry drops.
    pub(crate) fn remove_publication(&mut self, id: u64) -> Option<PublicationEntry> {
        let entry = self.publications.remove(&id)?;
        self.update_published();
        self.authorize_all();
        Some(entry)
    }

    /// Clears every publication, as the node shuts down.
    pub(crate) fn clear_publications(&mut self) {
        self.publications.clear();
        self.update_published();
    }

    /// Sets [`published`](Self::published) from the publications.
    fn update_published(&self) {
        let paths = self
            .publications
            .values()
            .map(|entry| entry.path.clone())
            .collect();
        self.published.set(paths).ok();
    }

    /// Sets the audience of publication `id`, and re-authorizes every link.
    pub(crate) fn set_audience(&mut self, id: u64, audience: AudienceKind) {
        let Some(entry) = self.publications.get_mut(&id) else {
            return;
        };
        if entry.audience == audience {
            return;
        }
        debug!(path = %entry.path, ?audience, "audience changed");
        entry.audience = audience;
        self.warn_hidden_parents(id);
        self.authorize_all();
    }

    /// Returns the pairs of publication `id` and one nested with it, upper
    /// path first, in which the lower one hides the upper one from some link.
    ///
    /// A link's grant is a set of prefixes, each covering its subtree, so a
    /// link the lower publication's audience leaves out cannot see the upper
    /// one either (see [`moq_ext_access::visible_paths`]).
    fn hidden_parents(&self, id: u64) -> Vec<(&Path, &Path)> {
        let Some(entry) = self.publications.get(&id) else {
            return Vec::new();
        };
        self.publications
            .iter()
            .filter(|(other, _)| **other != id)
            .filter_map(|(_, other)| {
                if beneath(&other.path, &entry.path) {
                    Some((entry, other))
                } else if beneath(&entry.path, &other.path) {
                    Some((other, entry))
                } else {
                    None
                }
            })
            .filter(|(upper, lower)| hides(&lower.audience, &upper.audience))
            .map(|(upper, lower)| (&upper.path, &lower.path))
            .collect()
    }

    /// Warns about each publication that publication `id` hides, or that hides it.
    fn warn_hidden_parents(&self, id: u64) {
        for (upper, lower) in self.hidden_parents(id) {
            warn!(
                %upper,
                %lower,
                "a publication beneath another has a narrower audience, so links \
                 outside it cannot see the upper one either"
            );
        }
    }

    /// Applies a new decision about the session on link `id`.
    ///
    /// `None` is a rejection: the session may do nothing from now on.
    pub(crate) fn decided(&mut self, id: LinkId, authorization: Option<Authorization>) {
        if let Some(LinkEntry {
            role: LinkRole::Direct { authorized, .. },
            ..
        }) = self.links.get_mut(&id)
        {
            *authorized = authorization.map(Authorized::new);
            self.authorize(id);
        }
    }

    /// Takes the rights of the session on link `id`, whose authorization expired.
    ///
    /// The session has no rights until a new decision applies.
    pub(crate) fn lapse(&mut self, id: LinkId) {
        if let Some(LinkEntry {
            role:
                LinkRole::Direct {
                    authorized: Some(authorized),
                    ..
                },
            ..
        }) = self.links.get_mut(&id)
            && !authorized.lapsed
        {
            authorized.lapsed = true;
            self.authorize(id);
        }
    }

    /// Returns the authorization of the newest session with `peer` that holds one.
    pub(crate) fn newest_authorization(&self, peer: &EndpointId) -> Option<&Authorization> {
        self.links
            .values()
            .rev()
            .filter(|link| link.peer() == Some(peer))
            .find_map(LinkEntry::authorized)
            .map(|authorized| &authorized.authorization)
    }

    /// Returns what the session on link `id` may do.
    ///
    /// That is its authorization's grant and its peer's claimed paths.
    ///
    /// A lapsed or missing authorization grants nothing.
    pub(crate) fn session_grant(&self, id: LinkId) -> Grant {
        let Some(link) = self.links.get(&id) else {
            return Grant::nothing();
        };
        let base = match (link.peer(), admitted(link.authorized())) {
            (Some(peer), Some(base)) => self.member_grant(peer, base),
            _ => Grant::nothing(),
        };
        self.effective_grant(link.peer(), &base)
    }

    /// Returns `base` as the peer groups shape it for `peer`.
    ///
    /// Under a peer group's root the peer group decides alone, whatever
    /// `base` grants there: a member may publish under `<root>/<peer>`, or
    /// anywhere under the root with open paths, and anyone else nothing. A
    /// member may also read everything under the root. A prefix of `base`
    /// above a root, such as the empty one, stays whole, since a grant cannot
    /// leave a subtree out.
    fn member_grant(&self, peer: &EndpointId, mut base: Grant) -> Grant {
        for peer_group in self.peer_groups.values() {
            let root = peer_group.paths.domain();
            let own = peer_group.publish_of(peer);
            let mut publish: Prefixes = std::mem::take(&mut base.publish)
                .into_iter()
                .flat_map(|prefix| match root.matches(prefix.as_str()) {
                    true => Prefixes::from(prefix).intersect(&own),
                    // TODO(upstream): a moq grant that carried excluded
                    // prefixes could leave the root out of a prefix above it.
                    false => Prefixes::from(prefix),
                })
                .collect();
            publish.extend(own);
            base.publish = publish;
            if peer_group.members.contains(peer) {
                base.subscribe.extend(root);
            }
        }
        base
    }

    /// Adds one claim on `path` for `peer`, and widens the peer's links to it.
    pub(crate) fn claim_path(&mut self, peer: EndpointId, path: &Path) -> Result<(), ClaimRefused> {
        if self.closed {
            return Err(ClaimRefused::Closed);
        }
        let paths = self.claims.entry(peer).or_default();
        if let Some(count) = paths.get_mut(path) {
            *count += 1;
            return Ok(());
        }
        let bytes: usize = paths.keys().map(|path| path.as_str().len()).sum();
        if paths.len() >= MAX_CLAIMED_PATHS || bytes + path.as_str().len() > MAX_CLAIMED_BYTES {
            return Err(ClaimRefused::TooMany);
        }
        paths.insert(path.clone(), 1);
        self.authorize_peer(&peer);
        Ok(())
    }

    /// Drops one claim on `path` for `peer`, and narrows the peer's links if it was the last.
    pub(crate) fn release_path(&mut self, peer: &EndpointId, path: &Path) {
        let Some(paths) = self.claims.get_mut(peer) else {
            return;
        };
        let Some(count) = paths.get_mut(path) else {
            return;
        };
        *count -= 1;
        if *count > 0 {
            return;
        }
        paths.remove(path);
        if paths.is_empty() {
            self.claims.remove(peer);
        }
        self.authorize_peer(peer);
    }

    /// Returns `base` widened by the claimed paths of `peer` it does not cover yet.
    ///
    /// A claimed path that `base` already lets the peer publish adds nothing,
    /// but stays recorded, so it takes effect if the base narrows. So does a
    /// claimed path at, under or above a peer group's root, where the peer
    /// group decides alone.
    pub(crate) fn effective_grant(&self, peer: Option<&EndpointId>, base: &Grant) -> Grant {
        let Some(paths) = peer.and_then(|peer| self.claims.get(peer)) else {
            return base.clone();
        };
        paths
            .keys()
            .filter(|path| !base.allows_publish(path.as_str()))
            .filter(|path| self.peer_group_overlapping(path).is_none())
            .fold(base.clone(), |grant, path| {
                grant
                    .with_publish_prefix(path.as_str())
                    .expect("a claimed path passed check_path, so it is a valid prefix")
            })
    }

    /// Re-authorizes every link with `peer`.
    fn authorize_peer(&self, peer: &EndpointId) {
        for (id, link) in &self.links {
            if link.peer() == Some(peer) {
                self.authorize(*id);
            }
        }
    }

    /// Returns the publication at `path`, if any.
    pub(crate) fn publication_at(&self, path: &Path) -> Option<u64> {
        self.publications
            .iter()
            .find(|(_, publication)| publication.path == *path)
            .map(|(id, _)| *id)
    }

    /// Re-authorizes every link for what it may see now.
    ///
    /// Costs links times publications under the node lock, on every change of
    /// a publication or an audience. That is fine at today's sizes, tens of
    /// each. A node with thousands of either needs an index by path.
    fn authorize_all(&self) {
        for id in self.links.keys() {
            self.authorize(*id);
        }
    }

    /// Re-authorizes link `id` for what it may see now.
    ///
    /// moq skips a grant equal to the last one, so a change that leaves the
    /// link's view alone costs its session nothing.
    fn authorize(&self, id: LinkId) {
        let Some(link) = self.links.get(&id) else {
            return;
        };
        let grant = self.link_grant(id, link);
        link.auth.authorize(&grant);
    }

    /// Returns the moq grant of link `id`, from a session's authorization.
    ///
    /// A media relay may do everything before audiences. A session without an
    /// authorization, or with a lapsed one, may do nothing. A standby session
    /// may announce nothing (see [`Self::is_standby`]). The grant carries the
    /// authorization's expiry.
    pub(crate) fn link_grant(&self, id: LinkId, link: &LinkEntry) -> auth::Grant {
        match &link.role {
            LinkRole::Relay { .. } => self.link_view(Viewer::Relay, &Grant::everything()),
            LinkRole::Direct {
                peer,
                forwarder,
                authorized,
            } => {
                let mut grant = self.direct_grant(peer, *forwarder, authorized.as_ref());
                if self.is_standby(id, peer) {
                    grant.publish = Default::default();
                }
                grant
            }
        }
    }

    /// Returns the moq grant of a direct session with `peer`, before standby.
    ///
    /// The peer groups shape what `authorized` grants, and a missing or
    /// lapsed authorization grants nothing. A session the peer dialed as a
    /// forwarder sees `Granted` publications only. The grant carries the
    /// authorization's expiry.
    pub(crate) fn direct_grant(
        &self,
        peer: &EndpointId,
        forwarder: bool,
        authorized: Option<&Authorized>,
    ) -> auth::Grant {
        let base =
            admitted(authorized).map_or_else(Grant::nothing, |base| self.member_grant(peer, base));
        let viewer = match forwarder {
            true => Viewer::Forwarder(peer),
            false => Viewer::Direct(peer),
        };
        let mut grant = self.link_view(viewer, &base);
        grant.expires = authorized.and_then(|authorized| authorized.expires);
        grant
    }

    /// Returns the moq grant of a link, from the publications it may see.
    ///
    /// Its subscribe half lists the paths of the publications whose
    /// audience admits the link, within `base`. Its publish half is `base`'s
    /// for a session, and anything for a media relay, which is trusted with what it
    /// forwards.
    pub(crate) fn link_view(&self, viewer: Viewer<'_, EndpointId>, base: &Grant) -> auth::Grant {
        let peer = match viewer {
            Viewer::Direct(peer) | Viewer::Forwarder(peer) => Some(peer),
            // A media relay. A new viewer kind needs its own arm here, or it
            // publishes everything.
            _ => None,
        };
        let base = &self.effective_grant(peer, base);
        let publish = match peer {
            Some(_) => base.publish.clone(),
            None => Prefixes::all(),
        };
        let subscribe = moq_ext_access::visible_paths(
            self.publications
                .values()
                .map(|publication| (publication.path.as_str(), &publication.audience)),
            base,
            viewer,
        );
        let mut grant = auth::Grant::default();
        grant.publish = publish;
        grant.subscribe = subscribe;
        grant
    }

    /// Fails if a new peer group at `root` would overlap another peer group or a publication.
    ///
    /// A peer group's root may neither cover nor lie under another peer
    /// group's root, and no publication may exist under it yet: one there
    /// is for another audience, or for a peer group that ended, which must
    /// not reach the new one's members.
    pub(crate) fn check_peer_group_root(&self, root: &Path) -> Result<(), Error> {
        if let Some(other) = self.peer_group_overlapping(root) {
            return Err(e!(Error::PeerGroupOverlap {
                root: root.clone(),
                other: other.root.clone()
            }));
        }
        if let Some(publication) = self
            .publications
            .values()
            .find(|publication| publication.path.has_prefix(root))
        {
            return Err(e!(Error::NotPeerGroupAudience {
                path: publication.path.clone(),
                root: Some(root.clone())
            }));
        }
        Ok(())
    }

    /// Returns the peer group whose root covers `path` or lies under it, if any.
    fn peer_group_overlapping(&self, path: &Path) -> Option<&PeerGroupEntry> {
        self.peer_groups.values().find(|peer_group| {
            path.has_prefix(&peer_group.root) || peer_group.root.has_prefix(path)
        })
    }

    /// Reports whether `path` lies under a peer group's root.
    pub(crate) fn in_peer_group(&self, path: &Path) -> bool {
        self.peer_groups
            .values()
            .any(|peer_group| path.has_prefix(&peer_group.root))
    }

    /// Returns `audience` as of now, with a peer group's members from the registry.
    ///
    /// A peer group that does not exist has no members.
    pub(crate) fn audience_kind(&self, audience: &Audience) -> AudienceKind {
        AudienceKind::of(audience, |id| self.peer_group_members(id))
    }

    /// Returns the members of peer group `id`, or none if it does not exist.
    fn peer_group_members(&self, id: &PeerGroupId) -> BTreeSet<EndpointId> {
        self.peer_groups
            .get(id)
            .map(|peer_group| peer_group.members.clone())
            .unwrap_or_default()
    }

    /// Sets the audience of each publication for peer group `id` to its current members.
    fn refresh_peer_group_audiences(&mut self, id: PeerGroupId) {
        let members = self.peer_group_members(&id);
        for entry in self.publications.values_mut() {
            if let AudienceKind::PeerGroup(peer_group, current) = &mut entry.audience
                && *peer_group == id
            {
                current.clone_from(&members);
            }
        }
    }

    /// Adds peer group `id`, and re-authorizes every link, whose grants it shapes under its root.
    pub(crate) fn add_peer_group(&mut self, id: PeerGroupId, peer_group: PeerGroupEntry) {
        self.peer_groups.insert(id, peer_group);
        self.authorize_all();
    }

    /// Removes peer group `id`, and re-authorizes every link.
    ///
    /// Its publications stay, and reach nobody from now on.
    pub(crate) fn remove_peer_group(&mut self, id: PeerGroupId) {
        let Some(peer_group) = self.peer_groups.remove(&id) else {
            return;
        };
        let orphaned = self
            .publications
            .values()
            .filter(|entry| matches!(entry.audience, AudienceKind::PeerGroup(of, _) if of == id))
            .count();
        match orphaned {
            0 => info!(root = %peer_group.root, "peer group ended"),
            _ => warn!(
                root = %peer_group.root,
                orphaned,
                "peer group ended while publications for it live, which now reach nobody"
            ),
        }
        self.refresh_peer_group_audiences(id);
        self.authorize_all();
    }

    /// Replaces the member list of peer group `id`, and re-authorizes every link.
    pub(crate) fn set_peer_group_members(
        &mut self,
        id: PeerGroupId,
        members: BTreeSet<EndpointId>,
    ) {
        let Some(peer_group) = self.peer_groups.get_mut(&id) else {
            return;
        };
        if peer_group.members == members {
            return;
        }
        peer_group.members = members;
        self.refresh_peer_group_audiences(id);
        self.authorize_all();
    }

    /// Returns the link whose peer carries `hop`, if any.
    pub(crate) fn link_with_hop(&self, hop: NodeId) -> Option<LinkId> {
        self.links
            .iter()
            .find(|(_, link)| link.hop == hop)
            .map(|(id, _)| *id)
    }

    /// Reports whether a relay link feeds the route table.
    pub(crate) fn has_relays(&self) -> bool {
        self.links.values().any(LinkEntry::is_consuming_relay)
    }
}

/// Returns what every link of the node serves its peer: the table's local view.
///
/// It hides every route the node learned from a peer or a media relay, so the node
/// never carries traffic between two of its links.
pub(crate) fn served(table: &origin::Producer) -> origin::Consumer {
    table.consume().local()
}

/// Returns the grant of an admitted session: `None` without an authorization or once it lapsed.
fn admitted(authorized: Option<&Authorized>) -> Option<Grant> {
    authorized
        .filter(|authorized| !authorized.lapsed)
        .map(|authorized| authorized.authorization.grant.clone())
}

/// Reports whether `path` lies strictly beneath `upper`.
fn beneath(path: &Path, upper: &Path) -> bool {
    path != upper
        && upper
            .as_str()
            .parse::<Prefix>()
            .is_ok_and(|prefix| prefix.matches(path.as_str()))
}

/// Reports whether a publication for `lower` beneath one for `upper` hides
/// the upper one from a link that `upper` admits.
///
/// A media relay sees only `Granted` publications, so a `Peers` or
/// `PeerGroup` one beneath a `Granted` one always hides it from media relays.
/// Beneath a `Peers` or `PeerGroup` one, it hides the upper one from the
/// peers that the upper one admits and the lower one does not.
fn hides(lower: &AudienceKind, upper: &AudienceKind) -> bool {
    let lower = match lower {
        AudienceKind::Granted => return false,
        AudienceKind::Peers(lower) | AudienceKind::PeerGroup(_, lower) => lower,
        // An audience this node does not know may admit anyone, so assume it hides.
        _ => return true,
    };
    match upper {
        AudienceKind::Peers(upper) | AudienceKind::PeerGroup(_, upper) => !upper.is_subset(lower),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use iroh::SecretKey;
    use moq_net::origin::RouteOptions;

    use super::*;
    use crate::handshake::node_id;

    /// A route table, with the task that drives it.
    struct Table {
        producer: origin::Producer,
        _driver: AbortOnDropHandle<()>,
    }

    impl Table {
        /// Creates a route table and drives it on the current runtime.
        fn new() -> Self {
            let (producer, driver) = origin::Producer::new(origin::Config::default());
            let driver = tokio::spawn(async move {
                moq_net::clock::run(driver).await;
            });
            Self {
                producer,
                _driver: AbortOnDropHandle::new(driver),
            }
        }

        /// Returns a publication at `path` for `audience`, as `publish` records it.
        fn publication(&self, path: &str, audience: AudienceKind) -> PublicationEntry {
            let path = Path::new(path).expect("a valid path");
            let publication = self
                .producer
                .route(path.clone(), RouteOptions::hidden())
                .expect("a route");
            PublicationEntry {
                path,
                publication,
                audience,
                peers_task: None,
                audience_generation: 0,
                _closed_task: AbortOnDropHandle::new(tokio::spawn(async {})),
                withdrawn: CancellationToken::new(),
            }
        }
    }

    /// Returns the moq grant `state` gives link `id` now.
    fn grant_of(state: &State, id: LinkId) -> auth::Grant {
        state.link_grant(id, &state.links[&id])
    }

    /// Adds `link` as link `id`.
    fn add(state: &mut State, id: LinkId, link: LinkEntry) {
        state.add_link(id, link);
    }

    /// Returns a grant that lets a peer subscribe anywhere and publish under `live/<peer>/`.
    fn own_paths(peer: EndpointId) -> Grant {
        let own: moq_net::Prefix = format!("live/{peer}").parse().expect("a prefix");
        Grant::publish_under(own)
    }

    /// Returns a link entry for `role`, with a hop of its own.
    fn link(role: LinkRole) -> LinkEntry {
        LinkEntry {
            role,
            hop: node_id(&SecretKey::generate().public()),
            auth: auth::Handle::new(),
            latest_sample: LatestSample::default(),
        }
    }

    /// Returns a direct link with a peer of its own, whose session holds every right.
    fn direct() -> LinkEntry {
        direct_with(SecretKey::generate().public(), Grant::everything())
    }

    /// Returns a direct link with `peer`, whose session holds `grant`.
    fn direct_with(peer: EndpointId, grant: Grant) -> LinkEntry {
        LinkEntry {
            hop: node_id(&peer),
            ..link(LinkRole::Direct {
                peer,
                forwarder: false,
                authorized: Some(Authorized::new(grant.into())),
            })
        }
    }

    /// Returns a session that `peer` dialed as a forwarder, whose session holds `grant`.
    fn forwarder(peer: EndpointId, grant: Grant) -> LinkEntry {
        let mut link = direct_with(peer, grant);
        if let LinkRole::Direct { forwarder, .. } = &mut link.role {
            *forwarder = true;
        }
        link
    }

    /// Returns a relay link whose routes enter the table.
    fn relay() -> LinkEntry {
        link(LinkRole::Relay { consume: true })
    }

    #[test]
    fn link_with_hop_finds_the_link_of_a_hop() {
        let mut state = State::default();
        let direct = direct();
        let hop = direct.hop;
        add(&mut state, LinkId(1), direct);
        add(&mut state, LinkId(2), relay());
        assert_eq!(state.link_with_hop(hop), Some(LinkId(1)));
        let unknown = node_id(&SecretKey::generate().public());
        assert_eq!(state.link_with_hop(unknown), None);
    }

    #[test]
    fn only_the_oldest_session_with_a_peer_may_announce() {
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        let own = format!("live/{peer}/cam");
        add(&mut state, LinkId(1), direct_with(peer, own_paths(peer)));
        add(&mut state, LinkId(2), direct_with(peer, own_paths(peer)));
        add(&mut state, LinkId(3), direct());
        assert!(grant_of(&state, LinkId(1)).publish.matches(&own));
        let standby = grant_of(&state, LinkId(2));
        assert!(!standby.publish.matches(&own), "the standby may announce");
        assert_eq!(
            standby.subscribe,
            grant_of(&state, LinkId(1)).subscribe,
            "the standby serves what the first serves"
        );
        assert!(
            grant_of(&state, LinkId(3)).publish.matches("anything"),
            "another peer's session is no standby"
        );
        assert_eq!(state.session_grant(LinkId(2)), own_paths(peer));

        state.remove_link(LinkId(1));
        assert!(
            grant_of(&state, LinkId(2)).publish.matches(&own),
            "the standby did not take over"
        );
    }

    #[tokio::test]
    async fn a_ticket_claim_widens_the_policy_grant_to_its_path() {
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add(&mut state, LinkId(1), direct_with(peer, own_paths(peer)));
        let own = format!("live/{peer}/cam");
        let claimed = Path::new("shows/news").expect("a valid path");
        assert!(grant_of(&state, LinkId(1)).publish.matches(&own));
        assert!(
            !grant_of(&state, LinkId(1))
                .publish
                .matches(claimed.as_str())
        );

        state.claim_path(peer, &claimed).expect("claim");
        state.claim_path(peer, &claimed).expect("a second claim");
        let widened = grant_of(&state, LinkId(1));
        assert!(widened.publish.matches(claimed.as_str()));
        assert!(widened.publish.matches(&own), "the base grant stays");
        assert!(
            widened.publish.matches("shows/news/extra"),
            "a claim covers its path and every path beneath it"
        );
        assert!(!widened.publish.matches("shows/newsroom"));

        // The first release leaves the other claim in place.
        state.release_path(&peer, &claimed);
        assert!(
            grant_of(&state, LinkId(1))
                .publish
                .matches(claimed.as_str())
        );
        state.release_path(&peer, &claimed);
        assert!(
            !grant_of(&state, LinkId(1))
                .publish
                .matches(claimed.as_str())
        );

        // Another peer's claim does not reach this link.
        state
            .claim_path(SecretKey::generate().public(), &claimed)
            .expect("claim");
        assert!(
            !grant_of(&state, LinkId(1))
                .publish
                .matches(claimed.as_str())
        );
    }

    #[tokio::test]
    async fn an_audience_change_moves_a_publication_between_links() {
        let table = Table::new();
        let mut state = State::default();
        let alice_id = SecretKey::generate().public();
        add(
            &mut state,
            LinkId(1),
            direct_with(alice_id, Grant::everything()),
        );
        add(&mut state, LinkId(2), direct());

        let path = "live/me/cam";
        state.add_publication(
            10,
            table.publication(path, AudienceKind::Peers(BTreeSet::from([alice_id]))),
        );
        assert!(grant_of(&state, LinkId(1)).subscribe.matches(path));
        assert!(!grant_of(&state, LinkId(2)).subscribe.matches(path));

        state.set_audience(10, AudienceKind::Peers(BTreeSet::new()));
        assert!(!grant_of(&state, LinkId(1)).subscribe.matches(path));

        state.set_audience(10, AudienceKind::Granted);
        assert!(grant_of(&state, LinkId(1)).subscribe.matches(path));
        assert!(grant_of(&state, LinkId(2)).subscribe.matches(path));
    }

    #[tokio::test]
    async fn a_relay_link_sees_public_publications_only() {
        let table = Table::new();
        let mut state = State::default();
        let relay_id = SecretKey::generate().public();
        add(
            &mut state,
            LinkId(1),
            LinkEntry {
                hop: node_id(&relay_id),
                ..relay()
            },
        );

        // Even a `Peers` audience that names the relay's endpoint id stays off it.
        state.add_publication(
            10,
            table.publication(
                "live/me/private",
                AudienceKind::Peers(BTreeSet::from([relay_id])),
            ),
        );
        state.add_publication(
            11,
            table.publication("live/me/public", AudienceKind::Granted),
        );
        let grant = grant_of(&state, LinkId(1));
        assert!(!grant.subscribe.matches("live/me/private"));
        assert!(grant.subscribe.matches("live/me/public"));
        assert!(
            grant.publish.matches("anything/at/all"),
            "a relay is trusted with what it forwards"
        );
    }

    #[tokio::test]
    async fn a_removed_publication_leaves_every_grant() {
        let table = Table::new();
        let mut state = State::default();
        add(&mut state, LinkId(1), direct());
        add(&mut state, LinkId(2), relay());
        state.add_publication(10, table.publication("live/me/cam", AudienceKind::Granted));
        state.add_publication(11, table.publication("live/me/mic", AudienceKind::Granted));
        assert!(grant_of(&state, LinkId(1)).subscribe.matches("live/me/cam"));

        let removed = state.remove_publication(10).expect("the publication");
        assert_eq!(removed.path.as_str(), "live/me/cam");
        for id in [LinkId(1), LinkId(2)] {
            let grant = grant_of(&state, id);
            assert!(!grant.subscribe.matches("live/me/cam"), "{id:?}");
            assert!(grant.subscribe.matches("live/me/mic"), "{id:?}");
        }
        assert!(state.remove_publication(10).is_none());
    }

    #[test]
    fn a_claim_covers_the_paths_beneath_it_and_no_sibling() {
        let mut state = State::default();
        let bob = SecretKey::generate().public();
        let cam = Path::new(&format!("live/{bob}/cam")).expect("a valid path");
        state.claim_path(bob, &cam).expect("claimed");
        let grant = state.effective_grant(Some(&bob), &Grant::nothing());
        assert!(grant.allows_publish(&format!("live/{bob}/cam")));
        assert!(grant.allows_publish(&format!("live/{bob}/cam/hd")));
        assert!(!grant.allows_publish(&format!("live/{bob}/camx")));
        assert!(!grant.allows_publish(&format!("live/{bob}")));
    }

    #[tokio::test]
    async fn a_narrower_publication_beneath_another_hides_it_and_is_reported() {
        let table = Table::new();
        let mut state = State::default();
        add(&mut state, LinkId(1), relay());
        let (bob, carol) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let peers = |set: &[EndpointId]| AudienceKind::Peers(set.iter().copied().collect());
        let hidden = |state: &State, id| {
            state
                .hidden_parents(id)
                .into_iter()
                .map(|(upper, lower)| (upper.as_str().to_owned(), lower.as_str().to_owned()))
                .collect::<Vec<_>>()
        };
        let pair = vec![("live/me/cam".to_owned(), "live/me/cam/private".to_owned())];

        state.add_publication(10, table.publication("live/me/cam", AudienceKind::Granted));
        state.add_publication(11, table.publication("live/me/camx", peers(&[bob])));
        assert!(hidden(&state, 11).is_empty(), "camx is not beneath cam");
        assert!(grant_of(&state, LinkId(1)).subscribe.matches("live/me/cam"));

        state.add_publication(12, table.publication("live/me/cam/private", peers(&[bob])));
        assert_eq!(hidden(&state, 12), pair);
        assert_eq!(hidden(&state, 10), pair);
        assert!(
            !grant_of(&state, LinkId(1)).subscribe.matches("live/me/cam"),
            "the relay sees the parent of a publication it may not see"
        );

        // An audience beneath that admits everyone the upper one does hides nothing.
        state.set_audience(10, peers(&[bob]));
        assert!(hidden(&state, 12).is_empty());
        state.set_audience(12, peers(&[bob, carol]));
        assert!(hidden(&state, 12).is_empty());
        state.set_audience(10, peers(&[bob, carol]));
        state.set_audience(12, peers(&[bob]));
        assert_eq!(hidden(&state, 12), pair);
        state.set_audience(12, AudienceKind::Granted);
        assert!(hidden(&state, 12).is_empty());
    }

    #[tokio::test]
    async fn the_policy_grant_bounds_what_a_link_sees() {
        let table = Table::new();
        let mut state = State::default();
        add(&mut state, LinkId(1), direct());
        state.decided(LinkId(1), Some(Grant::nothing().into()));
        state.add_publication(10, table.publication("live/me/cam", AudienceKind::Granted));
        assert!(grant_of(&state, LinkId(1)).subscribe.is_empty());

        state.decided(LinkId(1), Some(Grant::subscribe_only().into()));
        assert!(grant_of(&state, LinkId(1)).subscribe.matches("live/me/cam"));
    }

    #[tokio::test]
    async fn each_session_of_a_peer_holds_its_own_authorization() {
        let table = Table::new();
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add(
            &mut state,
            LinkId(1),
            direct_with(peer, Grant::everything()),
        );
        add(
            &mut state,
            LinkId(2),
            direct_with(peer, Grant::everything()),
        );
        state.add_publication(10, table.publication("live/me/cam", AudienceKind::Granted));

        state.decided(LinkId(1), Some(Grant::nothing().into()));
        assert!(grant_of(&state, LinkId(1)).subscribe.is_empty());
        assert!(grant_of(&state, LinkId(2)).subscribe.matches("live/me/cam"));
        assert_eq!(
            state.newest_authorization(&peer),
            Some(&Grant::everything().into()),
            "the newest session's"
        );

        // A rejected session holds nothing, and the older one answers for the peer.
        state.decided(LinkId(2), None);
        assert!(grant_of(&state, LinkId(2)).subscribe.is_empty());
        assert_eq!(state.session_grant(LinkId(2)), Grant::nothing());
        assert_eq!(
            state.newest_authorization(&peer),
            Some(&Grant::nothing().into())
        );
        state.remove_link(LinkId(1));
        state.remove_link(LinkId(2));
        assert_eq!(state.newest_authorization(&peer), None);
    }

    #[test]
    fn a_lapsed_authorization_grants_nothing_until_a_decision() {
        let mut state = State::default();
        add(&mut state, LinkId(1), direct());
        state.lapse(LinkId(1));
        assert_eq!(state.session_grant(LinkId(1)), Grant::nothing());
        assert!(grant_of(&state, LinkId(1)).publish.is_empty());
        assert!(
            state
                .links
                .values()
                .next()
                .is_some_and(|link| link.authorized().is_some()),
            "the authorization stays for the policy to see"
        );
        state.decided(LinkId(1), Some(Grant::subscribe_only().into()));
        assert_eq!(state.session_grant(LinkId(1)), Grant::subscribe_only());
    }

    #[test]
    fn an_expired_authorization_lapses_when_stored() {
        let expired = Authorization {
            grant: Grant::everything(),
            expires: Some(SystemTime::now() - std::time::Duration::from_secs(1)),
        };
        assert!(admitted(Some(&Authorized::new(expired))).is_none());
    }

    /// The id of the peer group the peer group tests use.
    const PEER_GROUP: PeerGroupId = PeerGroupId(9);

    /// Adds peer group [`PEER_GROUP`] at `party`, with `members`.
    fn add_peer_group(state: &mut State, members: &[EndpointId]) {
        add_peer_group_at(state, "party", members);
    }

    /// Adds peer group [`PEER_GROUP`] at `root`, with `members`.
    fn add_peer_group_at(state: &mut State, root: &str, members: &[EndpointId]) {
        state.add_peer_group(
            PEER_GROUP,
            PeerGroupEntry {
                root: Path::new(root).expect("a path"),
                paths: Arc::new(LivePaths::with_root(root.parse().expect("a prefix"))),
                group: Weak::new(),
                members: members.iter().copied().collect(),
                open_paths: false,
            },
        );
    }

    /// Returns a grant that lets a peer publish under each of `prefixes`.
    fn publish_under(prefixes: &[&str]) -> Grant {
        let mut grant = Grant::nothing();
        grant.publish = prefixes
            .iter()
            .map(|prefix| prefix.parse::<Prefix>().expect("a prefix"))
            .collect();
        grant
    }

    #[test]
    fn a_member_publishes_only_its_own_paths_by_default() {
        let mut state = State::default();
        let (peer, other) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        add_peer_group(&mut state, &[peer, other]);
        add(&mut state, LinkId(1), direct_with(peer, Grant::nothing()));
        let grant = |state: &State| grant_of(state, LinkId(1));
        assert!(grant(&state).publish.matches(&format!("party/{peer}/cam")));
        assert!(
            !grant(&state).publish.matches(&format!("party/{other}/cam")),
            "another member's path"
        );
        assert!(
            !grant(&state).publish.matches("party/cam"),
            "a path outside every member's subtree"
        );
        assert_eq!(
            state.session_grant(LinkId(1)).publish,
            grant(&state).publish,
            "the session reports the grant its link applies"
        );

        state
            .peer_groups
            .get_mut(&PEER_GROUP)
            .expect("the peer group")
            .open_paths = true;
        state.authorize_all();
        assert!(
            grant(&state).publish.matches(&format!("party/{other}/cam")),
            "with open paths"
        );
    }

    /// Under a peer group's root, the peer group decides alone what each peer may publish.
    #[test]
    fn a_peer_group_root_keeps_each_peer_to_its_own_paths_whatever_the_policy_grants() {
        let mut state = State::default();
        let (member, other, outsider) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        add_peer_group(&mut state, &[member, other]);
        let policy = publish_under(&["party", "elsewhere"]);
        add(&mut state, LinkId(1), direct_with(member, policy.clone()));
        add(&mut state, LinkId(2), direct_with(outsider, policy));
        let member_grant = grant_of(&state, LinkId(1));
        assert!(member_grant.publish.matches(&format!("party/{member}/cam")));
        assert!(
            !member_grant.publish.matches(&format!("party/{other}/cam")),
            "the policy's grant on the root does not reach another member's paths"
        );
        assert!(!member_grant.publish.matches("party/cam"));
        assert!(
            member_grant.publish.matches("elsewhere/cam"),
            "beside the root"
        );
        let outsider_grant = grant_of(&state, LinkId(2));
        assert!(
            !outsider_grant
                .publish
                .matches(&format!("party/{outsider}/cam")),
            "a peer outside the peer group publishes nothing under its root"
        );
        assert!(outsider_grant.publish.matches("elsewhere/cam"));
        assert_eq!(
            state.session_grant(LinkId(2)).publish,
            outsider_grant.publish,
            "the session reports the grant its link applies"
        );
    }

    /// A ticket claim widens nothing at, under or above a peer group's root.
    #[test]
    fn a_claim_never_widens_a_grant_under_a_peer_group_root() {
        let (host, member, outsider) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let path = |path: String| Path::new(&path).expect("a path");

        let mut state = State::default();
        add_peer_group(&mut state, &[member]);
        add(
            &mut state,
            LinkId(1),
            direct_with(outsider, Grant::nothing()),
        );
        let cam = path(format!("party/{outsider}/cam"));
        state.claim_path(outsider, &cam).expect("claimed");
        assert!(
            !grant_of(&state, LinkId(1)).publish.matches(cam.as_str()),
            "a claim lets a peer outside the peer group publish under its root"
        );
        assert_eq!(
            state.session_grant(LinkId(1)).publish,
            grant_of(&state, LinkId(1)).publish
        );
        state.remove_peer_group(PEER_GROUP);
        assert!(
            grant_of(&state, LinkId(1)).publish.matches(cam.as_str()),
            "the claim stays recorded and applies once the peer group ends"
        );

        let mut state = State::default();
        add_peer_group_at(&mut state, &format!("party/{host}"), &[host, member]);
        add(&mut state, LinkId(1), direct_with(host, Grant::nothing()));
        state
            .claim_path(host, &path(format!("party/{host}")))
            .expect("claimed");
        let grant = grant_of(&state, LinkId(1));
        assert!(
            !grant.publish.matches(&format!("party/{host}/{member}/cam")),
            "a claim on the root lets the host publish in another member's name"
        );
        assert!(grant.publish.matches(&format!("party/{host}/{host}/cam")));

        let mut state = State::default();
        add_peer_group_at(&mut state, &format!("party/{host}/g"), &[host, member]);
        add(&mut state, LinkId(1), direct_with(host, Grant::nothing()));
        state
            .claim_path(host, &path(format!("party/{host}")))
            .expect("claimed");
        let grant = grant_of(&state, LinkId(1));
        assert!(
            !grant
                .publish
                .matches(&format!("party/{host}/g/{member}/cam")),
            "a claim above the root lets the host publish in another member's name"
        );
        assert!(grant.publish.matches(&format!("party/{host}/g/{host}/cam")));
    }

    #[test]
    fn a_peer_group_never_widens_a_rejected_or_lapsed_session() {
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add_peer_group(&mut state, &[peer]);
        add(&mut state, LinkId(1), direct_with(peer, Grant::nothing()));
        state.decided(LinkId(1), None);
        let path = format!("party/{peer}/cam");
        assert!(!grant_of(&state, LinkId(1)).publish.matches(&path));
        assert!(!state.session_grant(LinkId(1)).publish.matches(&path));
    }

    #[tokio::test]
    async fn a_peer_group_publication_follows_the_member_list() {
        let table = Table::new();
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add_peer_group(&mut state, &[]);
        add(
            &mut state,
            LinkId(1),
            direct_with(peer, Grant::everything()),
        );
        let audience = state.audience_kind(&Audience::PeerGroup(PEER_GROUP));
        state.add_publication(10, table.publication("party/me/cam", audience));
        let sees = |state: &State| grant_of(state, LinkId(1)).subscribe.matches("party/me/cam");
        assert!(!sees(&state), "not a member yet");
        state.set_peer_group_members(PEER_GROUP, BTreeSet::from([peer]));
        assert!(sees(&state), "a member");
        state.remove_peer_group(PEER_GROUP);
        assert!(!sees(&state), "the peer group ended");
        assert!(
            state
                .check_peer_group_root(&Path::new("party").expect("a path"))
                .is_err(),
            "a new peer group at the root would adopt the old one's publication"
        );
    }

    #[tokio::test]
    async fn a_forwarder_session_lists_granted_publications_only() {
        let table = Table::new();
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add_peer_group(&mut state, &[peer]);
        add(&mut state, LinkId(1), forwarder(peer, Grant::everything()));
        let members = BTreeSet::from([peer]);
        state.add_publication(
            10,
            table.publication(
                "party/me/cam",
                AudienceKind::PeerGroup(PEER_GROUP, members.clone()),
            ),
        );
        state.add_publication(
            11,
            table.publication("private", AudienceKind::Peers(members)),
        );
        state.add_publication(12, table.publication("public", AudienceKind::Granted));
        let grant = grant_of(&state, LinkId(1));
        assert!(!grant.subscribe.matches("party/me/cam"));
        assert!(!grant.subscribe.matches("private"));
        assert!(grant.subscribe.matches("public"));
        assert_eq!(
            state.session_grant(LinkId(1)).publish,
            grant.publish,
            "the session reports the grant its link applies"
        );
    }

    /// A forwarder session and a plain one with the same peer share one announcing session.
    ///
    /// Both sides then agree on which session carries announcements, and a
    /// path the peer announces arrives once.
    #[test]
    fn a_forwarder_session_and_a_plain_one_with_a_peer_announce_through_one() {
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add(&mut state, LinkId(1), forwarder(peer, Grant::everything()));
        add(
            &mut state,
            LinkId(2),
            direct_with(peer, Grant::everything()),
        );
        assert!(grant_of(&state, LinkId(1)).publish.matches("live/cam"));
        assert!(
            grant_of(&state, LinkId(2)).publish.is_empty(),
            "the newer session is a standby"
        );
        state.remove_link(LinkId(1));
        assert!(grant_of(&state, LinkId(2)).publish.matches("live/cam"));
    }
}
