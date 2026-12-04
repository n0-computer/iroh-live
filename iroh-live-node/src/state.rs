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
//! Of several sessions with one peer, only one may announce into the table:
//! the oldest whose token the peer accepted, or else the oldest (see
//! [`State::is_standby`]). A session a ticket opened announces into its
//! ticket subscription's origin instead, and counts for none of that.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Weak},
    time::SystemTime,
};

use iroh::EndpointId;
use moq_ext_access::{PeerGroupId, Viewer};
use moq_net::{Path, Prefix, Prefixes, auth, origin};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watchable;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    Error, Grant, LinkId, LinkKind,
    handshake::{Hop, Source},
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
    /// Tells the peer group's handle from a later one with the same root.
    handle: u64,
    /// The handle, so `Node::peer_group` can hand out the peer group that exists.
    #[debug(skip)]
    pub(crate) group: Weak<PeerGroupInner>,
    pub(crate) members: BTreeSet<EndpointId>,
    /// Whether every member may publish anywhere under the root.
    pub(crate) open_paths: bool,
}

impl PeerGroupEntry {
    /// Returns the entry of a new peer group at `root`, without members.
    pub(crate) fn new(
        root: Path,
        handle: u64,
        open_paths: bool,
        group: &Arc<PeerGroupInner>,
    ) -> Self {
        Self {
            root,
            handle,
            group: Arc::downgrade(group),
            members: BTreeSet::new(),
            open_paths,
        }
    }
}

/// A direct session's authorization, as the node applies it.
#[derive(Debug, Clone)]
pub(crate) struct Authorized {
    pub(crate) authorization: Authorization,
    /// The authorization's expiry on moq's clock, worked out once when it is stored.
    ///
    /// moq skips a grant equal to the last one, so the expiry must not move
    /// on every re-authorization.
    expires: Option<moq_net::time::Instant>,
    /// Whether the authorization expired before a new decision replaced it.
    ///
    /// A lapsed authorization grants nothing, so an expired token loses its
    /// rights at expiry, not when a slow policy answers.
    lapsed: bool,
}

impl Authorized {
    /// Returns `authorization` as the node applies it from now on.
    pub(crate) fn new(authorization: Authorization) -> Self {
        let left = authorization
            .expires
            .map(|expires| expires.duration_since(SystemTime::now()));
        Self {
            lapsed: matches!(left, Some(Err(_))),
            expires: left.and_then(|left| {
                moq_net::time::Instant::now().checked_add(left.unwrap_or_default())
            }),
            authorization,
        }
    }

    /// Returns the grant the session takes now: nothing once the authorization lapsed.
    fn grant(&self) -> Grant {
        match self.lapsed {
            true => Grant::nothing(),
            false => self.authorization.grant.clone(),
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
    pub(crate) hop: Hop,
    /// The link's sessions' authorization, which moq enforces on them.
    #[debug(skip)]
    pub(crate) auth: auth::Handle,
    /// The latest reading of the link's connection monitor.
    #[debug(skip)]
    pub(crate) latest_sample: LatestSample,
}

/// Whether a direct session is a forwarder session, and which side dialed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SessionKind {
    /// A session as any peer opens it.
    Plain,
    /// A session this node dialed as a forwarder, such as a media relay's pull.
    ForwarderDialed,
    /// A session the peer dialed as a forwarder, which sees `Granted` publications only.
    ForwarderAccepted,
}

impl SessionKind {
    /// Returns the kind of a session this node dials with `options`.
    pub(crate) fn dialed(options: &crate::ConnectOptions) -> Self {
        match options.forwarder {
            true => Self::ForwarderDialed,
            false => Self::Plain,
        }
    }

    /// Reports whether sessions of this kind and `other` compete for one announcing role.
    ///
    /// A forwarder session this node dialed is a class of its own: it has a
    /// standby rule of its own, and a plain session never stands in for it.
    fn same_class(self, other: Self) -> bool {
        (self == Self::ForwarderDialed) == (other == Self::ForwarderDialed)
    }
}

/// What a link is: a session with a peer, a media relay, or the media relay of a ticket.
#[derive(Debug)]
pub(crate) enum LinkRole {
    /// A direct session with `peer`, which takes its rights from the policy.
    Direct {
        peer: EndpointId,
        kind: SessionKind,
        /// What the policy decided for the session.
        ///
        /// `None` for a session that may do nothing: after a rejection, while
        /// it closes, and until a stale first decision is decided again.
        authorized: Option<Authorized>,
        /// Whether the session presented a token that the peer accepted.
        ///
        /// Such a session announces in place of older ones with the peer.
        accepted_token: bool,
        /// Whether a ticket opened the session for its subscription alone.
        ///
        /// Such a session announces into the subscription's origin, never
        /// the route table, sees none of the node's publications, and stands
        /// in for no other session with the peer.
        ticket: bool,
    },
    /// A media relay, trusted with every path it forwards.
    Relay {
        /// Whether the media relay's routes enter the route table.
        consume: bool,
    },
    /// The media relay a ticket names, which may announce only the ticket's
    /// broadcast and sees none of the node's publications.
    ///
    /// Its routes enter an origin of the ticket's subscription, never the
    /// route table.
    Ticket {
        /// What the media relay may announce: the ticket's name.
        prefix: Prefix,
    },
}

impl LinkEntry {
    /// Returns the kind of link this is.
    pub(crate) fn kind(&self) -> LinkKind {
        match self.role {
            LinkRole::Direct { .. } => LinkKind::Direct,
            LinkRole::Relay { .. } | LinkRole::Ticket { .. } => LinkKind::Relay,
        }
    }

    /// Returns the peer of a direct link, or `None` for a media relay.
    fn peer(&self) -> Option<&EndpointId> {
        match &self.role {
            LinkRole::Direct { peer, .. } => Some(peer),
            LinkRole::Relay { .. } | LinkRole::Ticket { .. } => None,
        }
    }

    /// Returns the peer and the session kind of a direct link, or `None` for a relay.
    fn session(&self) -> Option<(&EndpointId, SessionKind)> {
        match &self.role {
            LinkRole::Direct { peer, kind, .. } => Some((peer, *kind)),
            LinkRole::Relay { .. } | LinkRole::Ticket { .. } => None,
        }
    }

    /// Returns [`session`](Self::session) for a direct link that serves the node, not just one ticket.
    fn shared_session(&self) -> Option<(&EndpointId, SessionKind)> {
        self.session().filter(|_| !self.is_ticket_session())
    }

    /// Returns what the policy decided for a direct link's session.
    fn authorized(&self) -> Option<&Authorized> {
        match &self.role {
            LinkRole::Direct { authorized, .. } => authorized.as_ref(),
            LinkRole::Relay { .. } | LinkRole::Ticket { .. } => None,
        }
    }

    /// Reports whether this is a direct session a ticket opened for its subscription alone.
    fn is_ticket_session(&self) -> bool {
        matches!(self.role, LinkRole::Direct { ticket: true, .. })
    }

    /// Returns the peer of a direct link that serves the node, not just one ticket.
    fn shared_peer(&self) -> Option<&EndpointId> {
        self.peer().filter(|_| !self.is_ticket_session())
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
    /// Another session with the same peer, if any, may announce from now on.
    pub(crate) fn remove_link(&mut self, id: LinkId) {
        let Some(link) = self.links.remove(&id) else {
            return;
        };
        let Some((peer, kind)) = link.session() else {
            return;
        };
        if let Some(next) = self.primary_session_with(peer, kind) {
            debug!(
                peer = %peer.fmt_short(),
                removed = %id,
                %next,
                "the session that announces for the peer now",
            );
        }
        self.authorize_peer(peer);
    }

    /// Records that the peer accepted the token the session on link `id` presented.
    ///
    /// The session announces from now on, in place of older ones with the peer.
    pub(crate) fn token_accepted(&mut self, id: LinkId) {
        let Some(LinkEntry {
            role:
                LinkRole::Direct {
                    peer,
                    accepted_token,
                    ..
                },
            ..
        }) = self.links.get_mut(&id)
        else {
            return;
        };
        *accepted_token = true;
        let peer = *peer;
        self.authorize_peer(&peer);
    }

    /// Returns the session with `peer` in the class of `kind` that may announce.
    ///
    /// That is the oldest session of the class whose token the peer accepted,
    /// or else the oldest session of the class. A ticket's session is never
    /// one. The forwarder sessions this node dialed form a class of their
    /// own, see [`SessionKind::same_class`].
    fn primary_session_with(&self, peer: &EndpointId, kind: SessionKind) -> Option<LinkId> {
        let mut sessions = self.links.iter().filter(|(_, link)| {
            link.shared_session()
                .is_some_and(|(other, other_kind)| other == peer && kind.same_class(other_kind))
        });
        let oldest = sessions.clone().next().map(|(id, _)| *id);
        sessions
            .find(|(_, link)| {
                matches!(
                    link.role,
                    LinkRole::Direct {
                        accepted_token: true,
                        ..
                    }
                )
            })
            .map(|(id, _)| *id)
            .or(oldest)
    }

    /// Reports whether link `id` is a session with a peer that another session serves.
    ///
    /// A simultaneous dial, a dial racing an accept, or a dial that presents
    /// a token leaves two sessions with one peer, and both would announce the
    /// peer's broadcasts. moq-lite-06 announcements name no instance, so each
    /// session mints its own, and when the second session's route ranks first
    /// moq takes it for the peer replacing the broadcast: track requests in
    /// flight on the first session fail as unroutable, and the broadcast its
    /// readers hold takes no new tracks. A standby therefore may announce
    /// nothing. The session that announces is the oldest whose token the peer
    /// accepted, since only it carries what the token grants, or else the
    /// oldest. Link ids grow, so the oldest session has the lowest id.
    fn is_standby(&self, id: LinkId, peer: &EndpointId, kind: SessionKind) -> bool {
        self.links
            .get(&id)
            .is_some_and(|link| !link.is_ticket_session())
            && self
                .primary_session_with(peer, kind)
                .is_some_and(|primary| primary != id)
    }

    /// Adds a publication and re-authorizes every link for it.
    pub(crate) fn add_publication(&mut self, id: u64, publication: PublicationEntry) {
        self.publications.insert(id, publication);
        self.update_published();
        self.warn_shadowed_parents(id);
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
        self.warn_shadowed_parents(id);
        self.authorize_all();
    }

    /// Returns the pairs of publication `id` and one nested with it, upper
    /// path first, in which the lower one hides the upper one from some link.
    ///
    /// A link's grant is a set of prefixes, each covering its subtree, so a
    /// link the lower publication's audience leaves out cannot see the upper
    /// one either (see [`moq_ext_access::visible_paths`]).
    fn shadowed_parents(&self, id: u64) -> Vec<(&Path, &Path)> {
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
    fn warn_shadowed_parents(&self, id: u64) {
        for (upper, lower) in self.shadowed_parents(id) {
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
    ///
    /// A ticket's session does not count: its token speaks for the ticket alone.
    pub(crate) fn newest_authorization(&self, peer: &EndpointId) -> Option<&Authorization> {
        self.links
            .values()
            .rev()
            .filter(|link| link.shared_peer() == Some(peer))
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
            (Some(peer), Some(base)) => self.member_grant(peer, &base),
            _ => Grant::nothing(),
        };
        self.effective_grant(link.peer(), &base)
    }

    /// Returns `base` widened for each peer group that lists `peer`.
    ///
    /// The subscribe half gains `<root>`. The publish half gains
    /// `<root>/<peer>`, or the whole root for a peer group with open paths.
    fn member_grant(&self, peer: &EndpointId, base: &Grant) -> Grant {
        let mut grant = base.clone();
        for peer_group in self.peer_groups.values() {
            if !peer_group.members.contains(peer) {
                continue;
            }
            let Some(root) = subtree(&peer_group.root) else {
                continue;
            };
            match peer_group.open_paths {
                true => {
                    grant.publish.insert(root.clone());
                }
                false => grant
                    .publish
                    .extend(format!("{}/{peer}", peer_group.root).parse::<Prefix>().ok()),
            }
            grant.subscribe.insert(root);
        }
        grant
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
    /// but stays recorded, so it takes effect if the base narrows.
    pub(crate) fn effective_grant(&self, peer: Option<&EndpointId>, base: &Grant) -> Grant {
        let Some(paths) = peer.and_then(|peer| self.claims.get(peer)) else {
            return base.clone();
        };
        paths
            .keys()
            .filter(|path| !base.allows_publish(path.as_str()))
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
    /// a publication, an audience or a peer group. That is fine at today's
    /// sizes, tens of each. A node with thousands of either needs an index by
    /// path.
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
    /// A media relay may do everything before audiences. A ticket's media relay
    /// may announce the ticket and see nothing. A session without an
    /// authorization, or with a lapsed one, may do nothing. A standby session
    /// may announce nothing (see [`Self::is_standby`]), and a ticket's
    /// session sees nothing. The grant carries the authorization's expiry.
    fn link_grant(&self, id: LinkId, link: &LinkEntry) -> auth::Grant {
        match &link.role {
            LinkRole::Relay { .. } => self.link_view(Viewer::Relay, &Grant::everything()),
            LinkRole::Ticket { prefix } => {
                let mut grant = auth::Grant::default();
                grant.publish = Prefixes::from(prefix.clone());
                grant
            }
            LinkRole::Direct {
                peer,
                kind,
                authorized,
                ticket,
                ..
            } => {
                let mut grant = match admitted(authorized.as_ref()) {
                    Some(base) => self.session_view(peer, *kind, &base),
                    None => self.link_view(Viewer::Direct(peer), &Grant::nothing()),
                };
                if self.is_standby(id, peer, *kind) {
                    grant.publish = Default::default();
                }
                if *ticket {
                    grant.subscribe = Default::default();
                }
                grant.expires = authorized
                    .as_ref()
                    .and_then(|authorized| authorized.expires);
                grant
            }
        }
    }

    /// Returns the moq grant of an admitted direct session of `kind` with `peer`, before standby and expiry.
    ///
    /// `base` is the session's admitted grant, which each peer group that
    /// lists the peer widens. A session the peer dialed as a forwarder sees
    /// `Granted` publications only. On a session this node dialed as a
    /// forwarder, the peer may publish only at the paths claimed for it, as a
    /// media relay's pull claims the pulled path.
    pub(crate) fn session_view(
        &self,
        peer: &EndpointId,
        kind: SessionKind,
        base: &Grant,
    ) -> auth::Grant {
        let base = self.member_grant(peer, base);
        match kind {
            SessionKind::Plain => self.link_view(Viewer::Direct(peer), &base),
            SessionKind::ForwarderAccepted => self.link_view(Viewer::Forwarder(peer), &base),
            SessionKind::ForwarderDialed => {
                let mut grant = self.link_view(Viewer::Direct(peer), &base);
                grant.publish = self.effective_grant(Some(peer), &Grant::nothing()).publish;
                grant
            }
        }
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

    /// Fails if a peer group at `root` would overlap another peer group or a publication.
    ///
    /// A peer group's root may neither cover nor lie under another peer
    /// group's root, and every publication under it has to be for the peer
    /// group's audience.
    pub(crate) fn check_peer_group_root(&self, id: PeerGroupId, root: &Path) -> Result<(), Error> {
        if let Some(other) = self
            .peer_groups
            .values()
            .find(|other| root.has_prefix(&other.root) || other.root.has_prefix(root))
        {
            return Err(e!(Error::PeerGroupOverlap {
                root: root.clone(),
                other: other.root.clone()
            }));
        }
        if let Some(publication) = self.publications.values().find(|publication| {
            publication.path.has_prefix(root)
                && !matches!(publication.audience, AudienceKind::PeerGroup(peer_group, _) if peer_group == id)
        }) {
            return Err(e!(Error::NotPeerGroupAudience {
                path: publication.path.clone(),
                root: Some(root.clone())
            }));
        }
        Ok(())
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

    /// Adds peer group `id`, and re-authorizes every link for it.
    pub(crate) fn add_peer_group(&mut self, id: PeerGroupId, peer_group: PeerGroupEntry) {
        self.peer_groups.insert(id, peer_group);
        self.refresh_peer_group_audiences(id);
        self.authorize_all();
    }

    /// Removes peer group `id` if `handle` still names it, and re-authorizes every link.
    ///
    /// Returns whether the peer group was removed.
    pub(crate) fn remove_peer_group(&mut self, id: PeerGroupId, handle: u64) -> bool {
        if self
            .peer_groups
            .get(&id)
            .is_none_or(|peer_group| peer_group.handle != handle)
        {
            return false;
        }
        self.peer_groups.remove(&id);
        self.refresh_peer_group_audiences(id);
        self.authorize_all();
        true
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

    /// Returns the link whose peer announced a route from `source`.
    ///
    /// A route is attributed to the hop its session's peer declares, or else
    /// to the hop this node assigned the session. `None` for a route
    /// published on this node, and for an unknown hop while no media relay, or more
    /// than one, feeds the table.
    pub(crate) fn link_for(&self, source: Source) -> Option<LinkId> {
        let Source::Peer(_) = source else {
            return None;
        };
        if let Some(id) = Hop::of_route(source).and_then(|hop| self.link_with_hop(hop)) {
            return Some(id);
        }
        // moq-relay declares a hop of its own, not the one derived from its
        // endpoint id, and iroh-live-node peers always carry the derived one.
        // So an unknown hop is a relay's, but not one we can name if several
        // relays feed the table.
        let mut relays = self
            .links
            .iter()
            .filter(|(_, link)| link.is_consuming_relay())
            .map(|(id, _)| *id);
        match (relays.next(), relays.next()) {
            (Some(id), None) => Some(id),
            _ => None,
        }
    }

    /// Returns the link whose peer carries `hop` and announces into the route table, if any.
    ///
    /// Of several sessions with one peer, that is the one that may announce.
    pub(crate) fn link_with_hop(&self, hop: Hop) -> Option<LinkId> {
        let (id, link) = self.links.iter().find(|(_, link)| {
            link.hop == hop
                && !matches!(link.role, LinkRole::Ticket { .. })
                && !link.is_ticket_session()
        })?;
        link.session()
            .and_then(|(peer, kind)| self.primary_session_with(peer, kind))
            .or(Some(*id))
    }

    /// Reports whether a relay link feeds the route table.
    pub(crate) fn has_relays(&self) -> bool {
        self.links.values().any(LinkEntry::is_consuming_relay)
    }
}

/// Returns what every link of the node serves its peer: the table's local view.
///
/// It hides every route the node learned from a peer or a media relay, so the
/// node never carries traffic between two of its links.
///
/// It also announces paths with a segment that starts with `.`, such as a
/// peer group's hints under `<root>/.hint/`. moq leaves those out of a
/// default listing on the reading side, per local reader, so a remote
/// application that lists a root still does not see them. moq-lite-06, the
/// version iroh peers speak, has no way for a reader to ask for them, so
/// without this a hint would never reach another member. The grant and the
/// audience decide who gets such a path, as for any other path: a dot is
/// not access control.
// TODO(lite-07): moq-lite-07 carries the reader's opt-in on each request,
// and a Rust peer always opts in. `with_hidden(true)` then only changes what
// moq-lite-06 and moq-transport peers see.
pub(crate) fn served(table: &origin::Producer) -> origin::Consumer {
    table.consume().local().with_hidden(true)
}

/// Returns the grant of an admitted session: `None` without an authorization or once it lapsed.
fn admitted(authorized: Option<&Authorized>) -> Option<Grant> {
    authorized
        .filter(|authorized| !authorized.lapsed)
        .map(Authorized::grant)
}

/// Returns the prefix of `root`, which covers it and every path below it.
fn subtree(root: &Path) -> Option<Prefix> {
    root.as_str().parse().ok()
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

    /// A route table, with the task that drives it.
    struct Table {
        producer: origin::Producer,
        _driver: AbortOnDropHandle<()>,
    }

    impl Table {
        /// Creates a route table and drives it on the current runtime.
        fn new() -> Self {
            let hop = Hop::of(&SecretKey::generate().public());
            let (producer, driver) = origin::Producer::new(origin::Config::new(hop.id()));
            let driver = tokio::spawn(async move {
                moq_net::time::run(driver).await;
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
            hop: Hop::of(&SecretKey::generate().public()),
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
            hop: Hop::of(&peer),
            ..link(LinkRole::Direct {
                peer,
                kind: SessionKind::Plain,
                authorized: Some(Authorized::new(grant.into())),
                accepted_token: false,
                ticket: false,
            })
        }
    }

    /// Returns a relay link whose routes enter the table.
    fn relay() -> LinkEntry {
        link(LinkRole::Relay { consume: true })
    }

    /// Returns a route source with a hop no link carries.
    fn unknown_hop() -> Source {
        Source::Peer(Hop::of(&SecretKey::generate().public()).id().get())
    }

    #[test]
    fn link_for_maps_an_unknown_hop_to_the_only_relay() {
        let mut state = State::default();
        assert_eq!(state.link_for(unknown_hop()), None);

        add(&mut state, LinkId(1), direct());
        assert_eq!(state.link_for(unknown_hop()), None);

        add(&mut state, LinkId(2), relay());
        assert_eq!(state.link_for(unknown_hop()), Some(LinkId(2)));

        add(&mut state, LinkId(3), relay());
        assert_eq!(state.link_for(unknown_hop()), None);
    }

    #[test]
    fn link_for_ignores_a_relay_that_feeds_nothing() {
        let mut state = State::default();
        add(&mut state, LinkId(1), relay());
        add(
            &mut state,
            LinkId(2),
            link(LinkRole::Relay { consume: false }),
        );
        assert_eq!(state.link_for(unknown_hop()), Some(LinkId(1)));
    }

    #[test]
    fn link_for_finds_a_known_hop_and_skips_local_routes() {
        let mut state = State::default();
        let direct = direct();
        let hop = direct.hop;
        add(&mut state, LinkId(1), direct);
        add(&mut state, LinkId(2), relay());
        add(&mut state, LinkId(3), relay());
        assert_eq!(
            state.link_for(Source::Peer(hop.id().get())),
            Some(LinkId(1))
        );
        assert_eq!(state.link_for(Source::Local), None);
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

    #[test]
    fn a_session_whose_token_the_peer_accepted_announces_in_place_of_older_ones() {
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        let own = format!("live/{peer}/cam");
        add(&mut state, LinkId(1), direct_with(peer, own_paths(peer)));
        add(&mut state, LinkId(2), direct_with(peer, own_paths(peer)));
        assert!(!grant_of(&state, LinkId(2)).publish.matches(&own));

        state.token_accepted(LinkId(2));
        assert!(grant_of(&state, LinkId(2)).publish.matches(&own));
        assert!(
            !grant_of(&state, LinkId(1)).publish.matches(&own),
            "the older session still announces"
        );
        assert_eq!(state.link_with_hop(Hop::of(&peer)), Some(LinkId(2)));

        state.remove_link(LinkId(2));
        assert!(grant_of(&state, LinkId(1)).publish.matches(&own));
    }

    #[test]
    fn a_tickets_session_announces_for_its_ticket_alone() {
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        let own = format!("live/{peer}/cam");
        add(&mut state, LinkId(1), direct_with(peer, own_paths(peer)));
        let mut ticket = direct_with(peer, Grant::everything());
        let LinkRole::Direct { ticket: flag, .. } = &mut ticket.role else {
            unreachable!("a direct link")
        };
        *flag = true;
        add(&mut state, LinkId(2), ticket);
        add(&mut state, LinkId(3), direct_with(peer, own_paths(peer)));

        let ticket = grant_of(&state, LinkId(2));
        assert!(
            ticket.publish.matches(&own),
            "the ticket's session is a standby"
        );
        assert_eq!(
            ticket.subscribe,
            Prefixes::default(),
            "the ticket's session sees publications"
        );
        assert!(grant_of(&state, LinkId(1)).publish.matches(&own));
        assert!(
            !grant_of(&state, LinkId(3)).publish.matches(&own),
            "the ticket's session took the announcing role"
        );
        assert_eq!(state.link_with_hop(Hop::of(&peer)), Some(LinkId(1)));
        assert_eq!(
            state
                .newest_authorization(&peer)
                .map(|authorization| authorization.grant.clone()),
            Some(own_paths(peer)),
            "the ticket's token speaks for the peer"
        );

        state.remove_link(LinkId(1));
        assert!(grant_of(&state, LinkId(3)).publish.matches(&own));
        state.remove_link(LinkId(3));
        assert_eq!(state.link_with_hop(Hop::of(&peer)), None);
        assert!(state.newest_authorization(&peer).is_none());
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
                hop: Hop::of(&relay_id),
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
    async fn a_ticket_relay_may_announce_only_the_ticket_and_sees_nothing() {
        let table = Table::new();
        let mut state = State::default();
        let ticket = link(LinkRole::Ticket {
            prefix: "irl:ticket".parse().expect("a prefix"),
        });
        let hop = ticket.hop;
        add(&mut state, LinkId(1), ticket);
        state.add_publication(10, table.publication("live/me/cam", AudienceKind::Granted));
        let grant = grant_of(&state, LinkId(1));
        assert!(grant.subscribe.is_empty(), "{grant:?}");
        assert!(grant.publish.matches("irl:ticket"));
        assert!(!grant.publish.matches("live/other/cam"));
        assert_eq!(
            state.link_with_hop(hop),
            None,
            "its routes are not the table's"
        );
        assert!(!state.has_relays());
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
        let shadowed = |state: &State, id| {
            state
                .shadowed_parents(id)
                .into_iter()
                .map(|(upper, lower)| (upper.as_str().to_owned(), lower.as_str().to_owned()))
                .collect::<Vec<_>>()
        };
        let pair = vec![("live/me/cam".to_owned(), "live/me/cam/private".to_owned())];

        state.add_publication(10, table.publication("live/me/cam", AudienceKind::Granted));
        state.add_publication(11, table.publication("live/me/camx", peers(&[bob])));
        assert!(shadowed(&state, 11).is_empty(), "camx is not beneath cam");
        assert!(grant_of(&state, LinkId(1)).subscribe.matches("live/me/cam"));

        state.add_publication(12, table.publication("live/me/cam/private", peers(&[bob])));
        assert_eq!(shadowed(&state, 12), pair);
        assert_eq!(shadowed(&state, 10), pair);
        assert!(
            !grant_of(&state, LinkId(1)).subscribe.matches("live/me/cam"),
            "the relay sees the parent of a publication it may not see"
        );

        // An audience beneath that admits everyone the upper one does hides nothing.
        state.set_audience(10, peers(&[bob]));
        assert!(shadowed(&state, 12).is_empty());
        state.set_audience(12, peers(&[bob, carol]));
        assert!(shadowed(&state, 12).is_empty());
        state.set_audience(10, peers(&[bob, carol]));
        state.set_audience(12, peers(&[bob]));
        assert_eq!(shadowed(&state, 12), pair);
        state.set_audience(12, AudienceKind::Granted);
        assert!(shadowed(&state, 12).is_empty());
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
        assert!(state.newest_authorization(&peer).is_none());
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
        assert_eq!(Authorized::new(expired).grant(), Grant::nothing());
    }

    /// The id of the peer group the peer group tests use.
    const PEER_GROUP: PeerGroupId = PeerGroupId::from_bytes([9; 32]);

    /// Adds peer group [`PEER_GROUP`] at `party`, with `members`.
    fn add_peer_group(state: &mut State, members: &[EndpointId]) {
        state.add_peer_group(
            PEER_GROUP,
            PeerGroupEntry {
                root: Path::new("party").expect("a path"),
                handle: 1,
                group: Weak::new(),
                members: members.iter().copied().collect(),
                open_paths: false,
            },
        );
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
        assert!(state.remove_peer_group(PEER_GROUP, 1));
        assert!(!sees(&state), "the peer group ended");
    }

    #[tokio::test]
    async fn a_forwarder_session_lists_granted_publications_only() {
        let table = Table::new();
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        add_peer_group(&mut state, &[peer]);
        let mut link = direct_with(peer, Grant::everything());
        if let LinkRole::Direct { kind, .. } = &mut link.role {
            *kind = SessionKind::ForwarderAccepted;
        }
        add(&mut state, LinkId(1), link);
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
    }

    #[test]
    fn a_forwarder_session_this_node_dialed_publishes_only_claimed_paths() {
        let mut state = State::default();
        let peer = SecretKey::generate().public();
        let mut link = direct_with(peer, Grant::everything());
        if let LinkRole::Direct { kind, .. } = &mut link.role {
            *kind = SessionKind::ForwarderDialed;
        }
        add(&mut state, LinkId(1), link);
        let path = format!("live/{peer}/cam");
        assert!(!grant_of(&state, LinkId(1)).publish.matches(&path));
        state
            .claim_path(peer, &Path::new(&path).expect("a path"))
            .expect("claim");
        assert!(grant_of(&state, LinkId(1)).publish.matches(&path));
        assert!(!grant_of(&state, LinkId(1)).publish.matches("other/cam"));
    }
}
