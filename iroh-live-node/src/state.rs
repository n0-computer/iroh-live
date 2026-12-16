//! The node's bookkeeping: publications, links, and what each link may see.
//!
//! Everything here changes under one lock and never awaits, so `publish` and
//! `unpublish` are synchronous.
//!
//! Whenever a publication, an audience or the set of links changes, the state
//! computes every link's grant again and re-authorizes the link's session.
//! What links announce goes straight into the route table, so the state only
//! maps a route's hop back to its link (see [`State::link_with_hop`]). The
//! lock order is documented on `Shared::state`.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Weak},
    time::SystemTime,
};

use iroh::EndpointId;
use moq_ext_access::{LinkRole, PeerGroupId};
use moq_net::{NodeId, Path, Prefix, Prefixes, auth, origin};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watchable;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, trace, warn};

use crate::{
    Error, Grant, LinkId, LinkKind, LivePaths, PathConvention, PathOwnership,
    link::LatestSample,
    peer_group::PeerGroupInner,
    publish::{Audience, ResolvedAudience},
    relay::MediaRelayMode,
};

/// The node's publications and links.
#[derive(Debug)]
pub(crate) struct State {
    next_id: u64,
    /// The ownership rule that [`clamp`](Self::clamp) applies to every grant.
    paths: Arc<dyn PathConvention>,
    /// Whether an admitted peer also publishes at the paths it owns.
    publish_own_paths: bool,
    pub(crate) publications: BTreeMap<u64, PublicationEntry>,
    /// The paths of [`publications`](Self::publications), for `Node::published_paths`.
    pub(crate) published: Watchable<BTreeSet<Path>>,
    pub(crate) links: BTreeMap<LinkId, LinkEntry>,
    /// Set once the node shuts down. Nothing is added after that.
    pub(crate) closed: bool,
    /// The paths each peer may publish through claims, with the number of live claims on each.
    claims: HashMap<EndpointId, BTreeMap<Path, usize>>,
    /// Counts the calls to `Node::reauthorize` and `Node::reauthorize_all`.
    ///
    /// A session whose first decision started before the count moved may
    /// hold rights from before the call, so it registers with nothing and
    /// the policy decides about it again.
    pub(crate) reauthorized: u64,
    /// The node's peer groups, by id.
    pub(crate) peer_groups: BTreeMap<PeerGroupId, PeerGroupEntry>,
    /// Counts the changes to links and their grants, for reads over one link that check it again.
    reauthorized_links: watch::Sender<u64>,
}

#[cfg(test)]
impl Default for State {
    fn default() -> Self {
        Self::new(Arc::new(LivePaths::default()), false)
    }
}

/// A single peer group, as the grants use it.
#[derive(derive_more::Debug)]
pub(crate) struct PeerGroupEntry {
    pub(crate) root: Path,
    /// Places a member's paths under the root: `<root>/<member>`.
    pub(crate) paths: LivePaths,
    /// Points to the handles, so `Node::peer_group` refuses a root whose peer group still has one.
    #[debug(skip)]
    pub(crate) group: Weak<PeerGroupInner>,
    pub(crate) members: BTreeSet<EndpointId>,
}

/// A direct session's grant, as the node applies it.
#[derive(Debug, Clone)]
pub(crate) struct Authorized {
    pub(crate) grant: Grant,
    /// The grant's expiry on moq's wall clock.
    expires: Option<kio::clock::Wall>,
    /// Whether the grant expired before a new decision replaced it.
    ///
    /// A expired grant grants nothing, so an expired token loses its
    /// rights at expiry, not when a slow policy answers.
    is_expired: bool,
}

impl Authorized {
    /// Returns `grant` as the node applies it from now on.
    pub(crate) fn new(grant: Grant) -> Self {
        let is_expired = grant
            .expires
            .is_some_and(|expires| expires < SystemTime::now());
        // A time before 1970 has long passed.
        let expires = grant.expires.map(|expires| {
            kio::clock::Wall::try_from(expires).unwrap_or(kio::clock::Wall::UNIX_EPOCH)
        });
        Self {
            is_expired,
            expires,
            grant,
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
    pub(crate) audience: ResolvedAudience,
    /// The peer group whose members `audience` holds, for a `PeerGroup` audience.
    pub(crate) peer_group: Option<PeerGroupId>,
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
    /// The kind of link, with the state only that kind has.
    pub(crate) role: LinkState,
    /// The moq node id that tags this link's routes in the route table.
    pub(crate) hop: NodeId,
    /// The link's sessions' grant, which moq enforces on them.
    #[debug(skip)]
    pub(crate) auth: auth::Handle,
    /// The latest reading of the link's connection monitor.
    #[debug(skip)]
    pub(crate) latest_sample: LatestSample,
}

/// What a link is: a session with a peer, or a media relay.
#[derive(Debug)]
pub(crate) enum LinkState {
    /// A direct session with `peer`, which takes its rights from the policy.
    Direct {
        peer: EndpointId,
        /// Whether the peer dialed the session in the media relay role, which sees `Granted` publications only.
        media_relay_role: bool,
        /// What the policy decided for the session.
        ///
        /// `None` for a session that may do nothing, not even publish at its
        /// claims: after a rejection while it closes, and while the policy
        /// decides again about a first decision that a reauthorize call made
        /// stale.
        authorized: Option<Authorized>,
    },
    /// A media relay, trusted with every path it forwards.
    Relay {
        /// Which way media flows over the link.
        mode: MediaRelayMode,
        /// The peer group roots the media relay is trusted under.
        ///
        /// Under them it serves reads of the members' paths, and is offered
        /// the node's publications for those peer groups.
        trusted: Prefixes,
        /// The session with the media relay while one is up, for reads that go over it alone.
        session: Option<Box<moq_net::Session>>,
    },
}

impl LinkEntry {
    /// Returns the kind of link this is.
    pub(crate) fn kind(&self) -> LinkKind {
        match self.role {
            LinkState::Direct { .. } => LinkKind::Direct,
            LinkState::Relay { .. } => LinkKind::Relay,
        }
    }

    /// Returns the peer of a direct link, or `None` for a media relay.
    pub(crate) fn peer(&self) -> Option<&EndpointId> {
        match &self.role {
            LinkState::Direct { peer, .. } => Some(peer),
            LinkState::Relay { .. } => None,
        }
    }

    /// Returns what the policy decided for a direct link's session.
    fn authorized(&self) -> Option<&Authorized> {
        match &self.role {
            LinkState::Direct { authorized, .. } => authorized.as_ref(),
            LinkState::Relay { .. } => None,
        }
    }
}

impl State {
    /// Returns an empty state under the ownership rule `paths`.
    pub(crate) fn new(paths: Arc<dyn PathConvention>, publish_own_paths: bool) -> Self {
        Self {
            next_id: 0,
            paths,
            publish_own_paths,
            publications: BTreeMap::new(),
            published: Watchable::default(),
            links: BTreeMap::new(),
            closed: false,
            claims: HashMap::new(),
            reauthorized: 0,
            peer_groups: BTreeMap::new(),
            reauthorized_links: watch::Sender::new(0),
        }
    }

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
    pub(crate) fn remove_link(&mut self, id: LinkId) {
        self.links.remove(&id);
        self.links_changed();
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
    pub(crate) fn set_audience(&mut self, id: u64, audience: ResolvedAudience) {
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

    /// Returns the pairs of nested publications, one of them `id`, in which the lower hides the upper.
    ///
    /// Each pair lists the upper path first. A link's grant is a set of
    /// prefixes, each covering its subtree, so a link the lower publication's
    /// audience leaves out cannot see the upper one either (see
    /// [`moq_ext_access::visible_paths`]).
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
    /// `None` is a rejection: the session may do nothing from now on, its claims included.
    pub(crate) fn decided(&mut self, id: LinkId, grant: Option<Grant>) {
        if let Some(LinkEntry {
            role: LinkState::Direct { authorized, .. },
            ..
        }) = self.links.get_mut(&id)
        {
            *authorized = grant.map(Authorized::new);
            self.authorize(id);
        }
    }

    /// Removes the rights of the session on link `id`, whose grant expired.
    ///
    /// The session has no rights until a new decision applies.
    pub(crate) fn expire(&mut self, id: LinkId) {
        if let Some(LinkEntry {
            role:
                LinkState::Direct {
                    authorized: Some(authorized),
                    ..
                },
            ..
        }) = self.links.get_mut(&id)
            && !authorized.is_expired
        {
            authorized.is_expired = true;
            self.authorize(id);
        }
    }

    /// Returns the policy's grant of the newest session with `peer` that holds one, expired or not.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn newest_grant(&self, peer: &EndpointId) -> Option<&Grant> {
        self.links
            .values()
            .rev()
            .filter(|link| link.peer() == Some(peer))
            .find_map(LinkEntry::authorized)
            .map(|authorized| &authorized.grant)
    }

    /// Returns the grant of the newest session with `peer` whose grant has not expired.
    pub(crate) fn newest_admitted_grant(&self, peer: &EndpointId) -> Option<Grant> {
        self.links
            .values()
            .rev()
            .filter(|link| link.peer() == Some(peer))
            .find_map(|link| admitted(link.authorized()))
    }

    /// Returns the session grant of link `id`, see [`Self::session_grant_for`].
    pub(crate) fn session_grant(&self, id: LinkId) -> Grant {
        let Some(link) = self.links.get(&id) else {
            return Grant::nothing();
        };
        match link.peer() {
            Some(peer) => self.session_grant_for(peer, admitted(link.authorized())),
            None => Grant::nothing(),
        }
    }

    /// Returns the session grant of `peer` from `decided`, the policy's grant.
    ///
    /// The peer's claims widen it, and [`Self::clamp`] then cuts it to the
    /// ownership rule. `decided` is `None` for a missing, expired or
    /// rejected grant, which grants nothing at all: a claim widens only a
    /// grant the policy stands behind now.
    pub(crate) fn session_grant_for(&self, peer: &EndpointId, decided: Option<Grant>) -> Grant {
        let Some(mut grant) = decided else {
            return Grant::nothing();
        };
        if let Some(paths) = self.claims.get(peer) {
            let claimed = paths
                .keys()
                .filter_map(|path| path.as_str().parse::<Prefix>().ok());
            grant.publish.extend(claimed);
        }
        self.clamp(peer, grant)
    }

    /// Returns `grant` with what it lets `peer` publish cut down to the ownership rule.
    ///
    /// Inside the domain, the convention's domain and every peer group's
    /// root, only the paths `peer` owns remain. Outside it the grant stays as
    /// it is (see [`clamp_publish`](moq_ext_access::clamp_publish)). Before the
    /// cut, `peer` gains its own paths when `publish_own_paths` is set, and a
    /// peer group member gains its paths under the root and reads of the
    /// whole root.
    pub(crate) fn clamp(&self, peer: &EndpointId, mut grant: Grant) -> Grant {
        let mut domain = self.paths.domain();
        let mut own = self.paths.owned_paths_in_domain(peer, &Prefixes::all());
        if self.publish_own_paths {
            grant.publish.extend(own.iter().cloned());
        }
        for peer_group in self.peer_groups.values() {
            let root = peer_group.paths.domain();
            if peer_group.members.contains(peer) {
                let mine = peer_group.paths.owned_paths(peer, &Prefixes::all());
                own.extend(mine.iter().cloned());
                grant.publish.extend(mine);
                grant.subscribe.extend(root.iter().cloned());
            }
            domain.extend(root);
        }
        // Adds the own paths the rule cannot list up front, such as those
        // under a `PeerGroupRoots` area, beneath the prefixes the grant names.
        own.extend(self.paths.owned_paths_in_domain(peer, &grant.publish));
        let clamped = moq_ext_access::clamp_publish(&grant.publish, &domain, &own);
        if clamped != grant.publish {
            // Trace level, since this runs for every link on each publication
            // or audience change.
            trace!(peer = %peer.fmt_short(), granted = ?grant.publish, kept = ?clamped, "publish grant clamped to own paths");
        }
        grant.publish = clamped;
        grant
    }

    /// Returns whether every admitted peer publishes at its own paths, as on any node outside the media relay role.
    pub(crate) fn publishes_own_paths(&self) -> bool {
        self.publish_own_paths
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

    /// Re-authorizes every link with `peer`.
    fn authorize_peer(&self, peer: &EndpointId) {
        for (id, link) in &self.links {
            if link.peer() == Some(peer) {
                self.apply_grant(*id);
            }
        }
        self.links_changed();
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
    ///
    /// Signals [`watch_links`](Self::watch_links) once even without links,
    /// since a peer group's root that came or went changes what reads trust.
    fn authorize_all(&self) {
        for id in self.links.keys() {
            self.apply_grant(*id);
        }
        self.links_changed();
    }

    /// Re-authorizes link `id` for what it may see now.
    fn authorize(&self, id: LinkId) {
        self.apply_grant(id);
        self.links_changed();
    }

    /// Applies link `id`'s grant to its session, without signalling [`watch_links`](Self::watch_links).
    ///
    /// moq skips a grant equal to the last one, so a change that leaves the
    /// link's view alone costs its session nothing.
    fn apply_grant(&self, id: LinkId) {
        if let Some(link) = self.links.get(&id) {
            link.auth.authorize(&self.link_grant(link));
        }
    }

    /// Wakes the readers of [`watch_links`](Self::watch_links).
    fn links_changed(&self) {
        self.reauthorized_links
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Returns a receiver that changes whenever a link, its grant or a media relay's session changes.
    pub(crate) fn watch_links(&self) -> watch::Receiver<u64> {
        self.reauthorized_links.subscribe()
    }

    /// Returns the moq grant that the session of `link` enforces.
    ///
    /// A media relay the node reads from may publish everything. One the node
    /// publishes to sees the `Granted` publications and those of the peer
    /// groups it is trusted under.
    pub(crate) fn link_grant(&self, link: &LinkEntry) -> auth::Grant {
        match &link.role {
            // TODO(upstream): a moq grant that carried excluded prefixes
            // could keep the peer-group roots and this node's own paths out
            // of what a relay may announce here.
            LinkState::Relay { mode, trusted, .. } => {
                let mut grant =
                    self.moq_grant(LinkRole::MediaRelayLink, &Grant::everything(), trusted);
                if !mode.publishes() {
                    grant.subscribe = Prefixes::new();
                }
                if !mode.reads() {
                    grant.publish = Prefixes::new();
                }
                grant
            }
            LinkState::Direct {
                peer,
                media_relay_role,
                authorized,
            } => self.direct_link_grant(peer, *media_relay_role, authorized.as_ref()),
        }
    }

    /// Returns the link grant of a direct session with `peer`.
    ///
    /// A session the peer dialed in the media relay role sees `Granted` publications
    /// only. The grant includes the expiry of the policy's grant.
    pub(crate) fn direct_link_grant(
        &self,
        peer: &EndpointId,
        media_relay_role: bool,
        authorized: Option<&Authorized>,
    ) -> auth::Grant {
        let session = self.session_grant_for(peer, admitted(authorized));
        let role = match media_relay_role {
            true => LinkRole::MediaRelay(peer),
            false => LinkRole::Direct(peer),
        };
        let mut grant = self.moq_grant(role, &session, &Prefixes::new());
        grant.expires = authorized.and_then(|authorized| authorized.expires);
        grant
    }

    /// Returns the moq grant of a link in `role`, whose session grant is `session`.
    ///
    /// Its subscribe half lists the paths of the publications whose audience
    /// includes the link, within `session`. A media relay also gets the
    /// publications of each peer group whose root `trusted` covers, which it
    /// fans out to the members. Its publish half is `session`'s for a
    /// session, and everything for a media relay, which is trusted with what
    /// it forwards.
    fn moq_grant(
        &self,
        role: LinkRole<'_, EndpointId>,
        session: &Grant,
        trusted: &Prefixes,
    ) -> auth::Grant {
        let publish = match role {
            LinkRole::Direct(_) | LinkRole::MediaRelay(_) => session.publish.clone(),
            // A media relay link. A new role needs its own arm here, or it
            // publishes everything.
            _ => Prefixes::all(),
        };
        let subscribe = moq_ext_access::visible_paths(
            self.publications.values().map(|publication| {
                let peer_group = publication
                    .peer_group
                    .and_then(|id| self.peer_groups.get(&id));
                // A media relay trusted under the root fans the publication
                // out to the members, so it gets it only while there are some.
                let audience = match peer_group {
                    Some(peer_group)
                        if trusted.matches(peer_group.root.as_str())
                            && !peer_group.members.is_empty() =>
                    {
                        &ResolvedAudience::Granted
                    }
                    _ => &publication.audience,
                };
                (publication.path.as_str(), audience)
            }),
            session,
            role,
        );
        let mut grant = auth::Grant::default();
        grant.publish = publish;
        grant.subscribe = subscribe;
        grant
    }

    /// Fails if a new peer group at `root` would overlap `domain`, another peer group or a publication.
    ///
    /// `domain` is the node's convention's. A peer group's root may neither
    /// cover nor lie under a root declared there or another peer group's
    /// root, and no publication may exist under it yet: one there is for
    /// another audience, or for a peer group that ended, which must not reach
    /// the new one's members.
    pub(crate) fn check_peer_group_root(
        &self,
        root: &Path,
        domain: &Prefixes,
    ) -> Result<(), Error> {
        let other = domain
            .iter()
            .find(|prefix| prefix.overlaps(root.as_str()))
            .or_else(|| {
                self.peer_group_overlapping(root)
                    .map(|other| other.paths.root())
            });
        if let Some(other) = other {
            return Err(e!(Error::RootOverlap {
                root: root.clone(),
                other: other.clone()
            }));
        }
        if let Some(publication) = self
            .publications
            .values()
            .find(|publication| publication.path.has_prefix(root))
        {
            return Err(e!(Error::PeerGroupMismatch {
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

    /// Returns the peer group whose root covers `path`, if any.
    pub(crate) fn peer_group_at(&self, path: &Path) -> Option<(PeerGroupId, &PeerGroupEntry)> {
        self.peer_groups
            .iter()
            .find(|(_, peer_group)| path.has_prefix(&peer_group.root))
            .map(|(id, peer_group)| (*id, peer_group))
    }

    /// Returns the id of the peer group whose root covers `path`, if any.
    pub(crate) fn root_at(&self, path: &Path) -> Option<PeerGroupId> {
        self.peer_group_at(path).map(|(id, _)| id)
    }

    /// Returns the owner of `path` under a peer group's root or the node's rule.
    pub(crate) fn owner_of(&self, path: &Path) -> Option<EndpointId> {
        match self.peer_group_at(path) {
            Some((_, peer_group)) => peer_group.paths.owner_of(path.as_str()),
            None => self.paths.owner_of(path.as_str()),
        }
    }

    /// Returns `audience` as of now, with a peer group's members from the registry.
    ///
    /// A peer group that does not exist has no members.
    pub(crate) fn audience_kind(&self, audience: &Audience) -> ResolvedAudience {
        ResolvedAudience::of(audience, |id| self.peer_group_members(id))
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
            if entry.peer_group == Some(id) {
                entry.audience = ResolvedAudience::Peers(members.clone());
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
            .filter(|entry| entry.peer_group == Some(id))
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
        debug!(root = %peer_group.root, members = members.len(), "peer group members changed");
        peer_group.members = members;
        self.refresh_peer_group_audiences(id);
        self.authorize_all();
    }

    /// Returns the link whose routes are tagged with `hop`, if any.
    pub(crate) fn link_with_hop(&self, hop: NodeId) -> Option<LinkId> {
        self.links
            .iter()
            .find(|(_, link)| link.hop == hop)
            .map(|(id, _)| *id)
    }

    /// Reports whether link `id` may serve `path` to a read that goes over its session alone.
    ///
    /// A direct session serves what its peer's session grant lets it publish.
    /// A media relay that feeds the route table serves any path outside peer
    /// group roots. Under a root it serves only if it is trusted under that
    /// root, and only a path of a current member, since the member list is
    /// this node's own.
    pub(crate) fn may_serve(&self, id: LinkId, path: &Path) -> bool {
        let Some(link) = self.links.get(&id) else {
            return false;
        };
        match &link.role {
            LinkState::Direct { .. } => self.session_grant(id).allows_publish(path.as_str()),
            LinkState::Relay { mode, trusted, .. } => {
                mode.reads()
                    && self.peer_group_at(path).is_none_or(|(_, peer_group)| {
                        trusted.matches(peer_group.root.as_str())
                            && peer_group
                                .paths
                                .owner_of(path.as_str())
                                .is_some_and(|owner| peer_group.members.contains(&owner))
                    })
            }
        }
    }

    /// Reports whether link `id` may serve `path` to a read made under peer group `root`.
    ///
    /// `None` stands for a read made outside every root. A read made under
    /// one root trusts other links than a read under another root or none, so
    /// once the root at the path changes, no link serves the read.
    pub(crate) fn may_serve_under(
        &self,
        id: LinkId,
        path: &Path,
        root: Option<PeerGroupId>,
    ) -> bool {
        self.root_at(path) == root && self.may_serve(id, path)
    }

    /// Reports whether a relay link may serve `path`, connected or not.
    pub(crate) fn has_relays_for(&self, path: &Path) -> bool {
        self.links.iter().any(|(id, link)| {
            matches!(link.role, LinkState::Relay { .. }) && self.may_serve(*id, path)
        })
    }

    /// Returns the live sessions of the relay links that may serve `path` to a read made under `root`.
    pub(crate) fn relay_sessions_for(
        &self,
        path: &Path,
        root: Option<PeerGroupId>,
    ) -> Vec<(LinkId, moq_net::Session)> {
        if self.root_at(path) != root {
            return Vec::new();
        }
        self.links
            .iter()
            .filter_map(|(id, link)| match &link.role {
                LinkState::Relay {
                    session: Some(session),
                    ..
                } if self.may_serve(*id, path) => Some((*id, (**session).clone())),
                _ => None,
            })
            .collect()
    }

    /// Sets or clears the session of relay link `id`, and wakes the readers of [`watch_links`](Self::watch_links).
    pub(crate) fn set_relay_session(&mut self, id: LinkId, up: Option<moq_net::Session>) {
        if let Some(LinkEntry {
            role: LinkState::Relay { session, .. },
            ..
        }) = self.links.get_mut(&id)
        {
            *session = up.map(Box::new);
            self.links_changed();
        }
    }
}

/// Returns what a link of the node serves its peer: the table's local view, tagged `link`.
///
/// It hides every route the node learned from a peer or a media relay, so the
/// node never passes traffic between two of its links. A link's grant decides
/// what the peer sees, and the peer's own grant may be narrower. moq-lite-07
/// leaves a broadcast outside the peer's grant off a dialed session when it
/// comes from this handle, while it would close the session over one
/// published from a [`Link::Local`](origin::Link::Local) handle.
pub(crate) fn served(table: &origin::Producer, link: origin::Link) -> origin::Consumer {
    table.clone().with_link(link).consume().local()
}

/// Returns the grant of an admitted session: `None` without an grant or once it expired.
fn admitted(authorized: Option<&Authorized>) -> Option<Grant> {
    authorized
        .filter(|authorized| !authorized.is_expired)
        .map(|authorized| authorized.grant.clone())
}

/// Reports whether `path` lies strictly beneath `upper`.
fn beneath(path: &Path, upper: &Path) -> bool {
    path != upper
        && upper
            .as_str()
            .parse::<Prefix>()
            .is_ok_and(|prefix| prefix.matches(path.as_str()))
}

/// Reports whether a `lower` audience beneath an `upper` one hides the upper publication from some link.
///
/// A media relay sees only `Granted` publications, so a `Peers` one beneath a
/// `Granted` one always hides it from media relays.
fn hides(lower: &ResolvedAudience, upper: &ResolvedAudience) -> bool {
    match (lower, upper) {
        (ResolvedAudience::Granted, _) => false,
        (ResolvedAudience::Peers(_), ResolvedAudience::Granted) => true,
        (ResolvedAudience::Peers(lower), ResolvedAudience::Peers(upper)) => !upper.is_subset(lower),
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

    /// Gives every peer `live/<peer>`, and also `stray/<peer>`, outside the domain.
    #[derive(Debug)]
    struct Stray;

    impl PathOwnership<EndpointId> for Stray {
        fn domain(&self) -> Prefixes {
            Prefixes::from("live".parse::<Prefix>().expect("a prefix"))
        }

        fn owned_paths(&self, peer: &EndpointId, within: &Prefixes) -> Prefixes {
            [format!("live/{peer}"), format!("stray/{peer}")]
                .iter()
                .map(|path| path.parse::<Prefix>().expect("a prefix"))
                .collect::<Prefixes>()
                .intersect(within)
        }

        fn owner_of(&self, _path: &str) -> Option<EndpointId> {
            None
        }
    }

    impl PathConvention for Stray {
        fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
            Ok(Path::new(&format!("live/{publisher}/{name}"))?)
        }
    }

    #[test]
    fn own_paths_outside_the_domain_are_never_granted() {
        let state = State::new(Arc::new(Stray), true);
        let peer = SecretKey::generate().public();
        let grant = state.clamp(&peer, Grant::subscribe_only());
        assert!(
            grant.allows_publish(&format!("live/{peer}/cam")),
            "{grant:?}"
        );
        assert!(
            !grant.allows_publish(&format!("stray/{peer}/cam")),
            "{grant:?}"
        );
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
        fn publication(&self, path: &str, audience: ResolvedAudience) -> PublicationEntry {
            let path = Path::new(path).expect("a valid path");
            let publication = self
                .producer
                .route(path.clone(), RouteOptions::hidden())
                .expect("a route");
            PublicationEntry {
                path,
                publication,
                audience,
                peer_group: None,
                peers_task: None,
                audience_generation: 0,
                _closed_task: AbortOnDropHandle::new(tokio::spawn(async {})),
                withdrawn: CancellationToken::new(),
            }
        }
    }

    /// Returns the moq grant `state` gives link `id` now.
    fn grant_of(state: &State, id: LinkId) -> auth::Grant {
        state.link_grant(&state.links[&id])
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
    fn link(role: LinkState) -> LinkEntry {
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
            ..link(LinkState::Direct {
                peer,
                media_relay_role: false,
                authorized: Some(Authorized::new(grant)),
            })
        }
    }

    /// Returns a session that `peer` dialed in the media relay role, whose session holds `grant`.
    fn media_relay_role(peer: EndpointId, grant: Grant) -> LinkEntry {
        let mut link = direct_with(peer, grant);
        if let LinkState::Direct {
            media_relay_role, ..
        } = &mut link.role
        {
            *media_relay_role = true;
        }
        link
    }

    /// Returns a relay link whose routes enter the table.
    fn relay() -> LinkEntry {
        link(LinkState::Relay {
            mode: MediaRelayMode::PublishAndRead,
            trusted: Prefixes::new(),
            session: None,
        })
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
            table.publication(path, ResolvedAudience::Peers(BTreeSet::from([alice_id]))),
        );
        assert!(grant_of(&state, LinkId(1)).subscribe.matches(path));
        assert!(!grant_of(&state, LinkId(2)).subscribe.matches(path));

        state.set_audience(10, ResolvedAudience::Peers(BTreeSet::new()));
        assert!(!grant_of(&state, LinkId(1)).subscribe.matches(path));

        state.set_audience(10, ResolvedAudience::Granted);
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
                ResolvedAudience::Peers(BTreeSet::from([relay_id])),
            ),
        );
        state.add_publication(
            11,
            table.publication("live/me/public", ResolvedAudience::Granted),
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
        state.add_publication(
            10,
            table.publication("live/me/cam", ResolvedAudience::Granted),
        );
        state.add_publication(
            11,
            table.publication("live/me/mic", ResolvedAudience::Granted),
        );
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
        let grant = state.session_grant_for(&bob, Some(Grant::subscribe_only()));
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
        let peers = |set: &[EndpointId]| ResolvedAudience::Peers(set.iter().copied().collect());
        let hidden = |state: &State, id| {
            state
                .hidden_parents(id)
                .into_iter()
                .map(|(upper, lower)| (upper.as_str().to_owned(), lower.as_str().to_owned()))
                .collect::<Vec<_>>()
        };
        let pair = vec![("live/me/cam".to_owned(), "live/me/cam/private".to_owned())];

        state.add_publication(
            10,
            table.publication("live/me/cam", ResolvedAudience::Granted),
        );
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
        state.set_audience(12, ResolvedAudience::Granted);
        assert!(hidden(&state, 12).is_empty());
    }

    #[tokio::test]
    async fn the_policy_grant_bounds_what_a_link_sees() {
        let table = Table::new();
        let mut state = State::default();
        add(&mut state, LinkId(1), direct());
        state.decided(LinkId(1), Some(Grant::nothing()));
        state.add_publication(
            10,
            table.publication("live/me/cam", ResolvedAudience::Granted),
        );
        assert!(grant_of(&state, LinkId(1)).subscribe.is_empty());

        state.decided(LinkId(1), Some(Grant::subscribe_only()));
        assert!(grant_of(&state, LinkId(1)).subscribe.matches("live/me/cam"));
    }

    #[tokio::test]
    async fn each_session_of_a_peer_holds_its_own_grant() {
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
        state.add_publication(
            10,
            table.publication("live/me/cam", ResolvedAudience::Granted),
        );

        state.decided(LinkId(1), Some(Grant::nothing()));
        assert!(grant_of(&state, LinkId(1)).subscribe.is_empty());
        assert!(grant_of(&state, LinkId(2)).subscribe.matches("live/me/cam"));
        assert_eq!(
            state.newest_grant(&peer),
            Some(&Grant::everything()),
            "the newest session's"
        );

        // A rejected session holds nothing, and the older one answers for the peer.
        state.decided(LinkId(2), None);
        assert!(grant_of(&state, LinkId(2)).subscribe.is_empty());
        assert_eq!(state.session_grant(LinkId(2)), Grant::nothing());
        assert_eq!(state.newest_grant(&peer), Some(&Grant::nothing()));
        state.remove_link(LinkId(1));
        state.remove_link(LinkId(2));
        assert_eq!(state.newest_grant(&peer), None);
    }

    /// A claim widens only a grant the policy stands behind, never an expired or rejected one.
    #[test]
    fn an_expired_or_rejected_session_loses_its_claims() {
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add(
            &mut state,
            LinkId(1),
            direct_with(peer, Grant::subscribe_only()),
        );
        let cam = Path::new(&format!("live/{peer}/cam")).expect("a valid path");
        state.claim_path(peer, &cam).expect("claimed");
        assert!(state.session_grant(LinkId(1)).allows_publish(cam.as_str()));

        state.expire(LinkId(1));
        assert_eq!(state.session_grant(LinkId(1)), Grant::nothing());
        assert!(grant_of(&state, LinkId(1)).publish.is_empty());

        state.decided(LinkId(1), Some(Grant::subscribe_only()));
        assert!(state.session_grant(LinkId(1)).allows_publish(cam.as_str()));
        state.decided(LinkId(1), None);
        assert_eq!(state.session_grant(LinkId(1)), Grant::nothing());
        assert!(grant_of(&state, LinkId(1)).publish.is_empty());
    }

    #[test]
    fn an_expired_grant_allows_nothing_until_a_decision() {
        let mut state = State::default();
        add(&mut state, LinkId(1), direct());
        let peer = *state.links[&LinkId(1)].peer().expect("a direct link");
        state.expire(LinkId(1));
        assert_eq!(state.session_grant(LinkId(1)), Grant::nothing());
        assert!(grant_of(&state, LinkId(1)).publish.is_empty());
        assert!(
            state
                .links
                .values()
                .next()
                .is_some_and(|link| link.authorized().is_some()),
            "the grant stays for the policy to see"
        );
        assert_eq!(
            state.newest_admitted_grant(&peer),
            None,
            "a is_expired grant lets a claim through"
        );
        state.decided(LinkId(1), Some(Grant::subscribe_only()));
        assert_eq!(state.session_grant(LinkId(1)), Grant::subscribe_only());
        assert_eq!(
            state.newest_admitted_grant(&peer),
            Some(Grant::subscribe_only())
        );
    }

    #[test]
    fn a_grant_expired_when_stored_allows_nothing() {
        let expired = Grant {
            expires: Some(SystemTime::now() - std::time::Duration::from_secs(1)),
            ..Grant::everything()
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
                paths: LivePaths::with_root(root.parse().expect("a prefix")),
                group: Weak::new(),
                members: members.iter().copied().collect(),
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
    fn a_member_publishes_only_its_own_paths() {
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

    /// An untrusted media relay may serve a member's path once the root goes, so a read records its root.
    #[test]
    fn an_untrusted_relay_serves_a_members_path_once_the_root_goes() {
        let member = SecretKey::generate().public();
        let mut state = State::default();
        add_peer_group(&mut state, &[member]);
        add(&mut state, LinkId(1), relay());
        let cam = Path::new(&format!("party/{member}/cam")).expect("a path");
        assert!(!state.may_serve(LinkId(1), &cam));
        state.remove_peer_group(PEER_GROUP);
        assert!(state.may_serve(LinkId(1), &cam));
    }

    /// A media relay trusted under a root is offered its peer group's publications only while the peer group has members.
    #[tokio::test]
    async fn a_trusted_relay_is_offered_nothing_of_an_empty_peer_group() {
        let table = Table::new();
        let member = SecretKey::generate().public();
        let mut state = State::default();
        add_peer_group(&mut state, &[member]);
        add(
            &mut state,
            LinkId(1),
            link(LinkState::Relay {
                mode: MediaRelayMode::PublishAndRead,
                trusted: Prefixes::from("party".parse::<Prefix>().expect("a prefix")),
                session: None,
            }),
        );
        let mut cam = table.publication(
            "party/me/cam",
            ResolvedAudience::Peers(BTreeSet::from([member])),
        );
        cam.peer_group = Some(PEER_GROUP);
        state.add_publication(10, cam);
        assert!(
            grant_of(&state, LinkId(1))
                .subscribe
                .matches("party/me/cam")
        );
        state.set_peer_group_members(PEER_GROUP, BTreeSet::new());
        assert!(
            !grant_of(&state, LinkId(1))
                .subscribe
                .matches("party/me/cam")
        );
    }

    /// A media relay link's mode decides what the node offers it and what it may publish into the node.
    #[tokio::test]
    async fn a_media_relay_mode_limits_its_link_grant() {
        let table = Table::new();
        let member = SecretKey::generate().public();
        let mut state = State::default();
        add_peer_group(&mut state, &[member]);
        let trusted = Prefixes::from("party".parse::<Prefix>().expect("a prefix"));
        for (id, mode) in [
            (1, MediaRelayMode::PublishAndRead),
            (2, MediaRelayMode::PublishOnly),
            (3, MediaRelayMode::ReadOnly),
        ] {
            add(
                &mut state,
                LinkId(id),
                link(LinkState::Relay {
                    mode,
                    trusted: trusted.clone(),
                    session: None,
                }),
            );
        }
        state.add_publication(
            10,
            table.publication("live/me/cam", ResolvedAudience::Granted),
        );
        let mut group_cam = table.publication(
            "party/me/cam",
            ResolvedAudience::Peers(BTreeSet::from([member])),
        );
        group_cam.peer_group = Some(PEER_GROUP);
        state.add_publication(11, group_cam);

        for (id, offered, publishes) in [(1, true, true), (2, true, false), (3, false, true)] {
            let grant = grant_of(&state, LinkId(id));
            assert_eq!(grant.subscribe.matches("live/me/cam"), offered, "link {id}");
            assert_eq!(
                grant.subscribe.matches("party/me/cam"),
                offered,
                "link {id}"
            );
            assert_eq!(
                grant.publish.matches("live/other/cam"),
                publishes,
                "link {id}"
            );
        }
    }

    /// A claim widens nothing at, under or above a peer group's root.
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
    fn a_peer_group_never_widens_a_rejected_or_expired_session() {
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
        let mut publication = table.publication("party/me/cam", audience);
        publication.peer_group = Some(PEER_GROUP);
        state.add_publication(10, publication);
        let sees = |state: &State| grant_of(state, LinkId(1)).subscribe.matches("party/me/cam");
        assert!(!sees(&state), "not a member yet");
        state.set_peer_group_members(PEER_GROUP, BTreeSet::from([peer]));
        assert!(sees(&state), "a member");
        state.remove_peer_group(PEER_GROUP);
        assert!(!sees(&state), "the peer group ended");
        assert!(
            state
                .check_peer_group_root(&Path::new("party").expect("a path"), &Prefixes::new())
                .is_err(),
            "a new peer group at the root would adopt the old one's publication"
        );
    }

    #[tokio::test]
    async fn a_media_relay_session_lists_granted_publications_only() {
        let table = Table::new();
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add_peer_group(&mut state, &[peer]);
        add(
            &mut state,
            LinkId(1),
            media_relay_role(peer, Grant::everything()),
        );
        let members = BTreeSet::from([peer]);
        state.add_publication(
            10,
            table.publication("party/me/cam", ResolvedAudience::Peers(members.clone())),
        );
        state.add_publication(
            11,
            table.publication("private", ResolvedAudience::Peers(members)),
        );
        state.add_publication(12, table.publication("public", ResolvedAudience::Granted));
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
}
