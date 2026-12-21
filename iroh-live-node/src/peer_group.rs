//! Peer groups, see [`PeerGroup`].

mod driver;
mod hint;
mod plan;
mod site;
#[cfg(test)]
mod site_tests;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeSet,
    sync::{Arc, PoisonError},
};

use iroh::EndpointId;
use moq_ext_access::PeerGroupId;
use moq_net::{Path, Prefix};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watcher;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, info, info_span, warn};

pub use self::{
    hint::HintError,
    site::{DirectLan, LinkView, SiteContext, SiteId, SiteRule},
};
use crate::{
    Audience, Error, Node, PublishBuilder, peer_area::spot_path, publish::check_path,
    state::PeerGroupEntry,
};

/// The site forwarding options of a peer group, for [`Node::peer_group_with`].
///
/// # Examples
///
/// ```no_run
/// # fn run(node: iroh_live_node::Node) -> Result<(), iroh_live_node::Error> {
/// use iroh_live_node::site::PeerGroupOptions;
///
/// // On a node that declares `groups/{group}/{peer}`.
/// let group = node.peer_group_with(
///     "groups/party",
///     PeerGroupOptions::default().with_site_forwarding(true),
/// )?;
/// # drop(group);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default)]
pub struct PeerGroupOptions {
    site_forwarding: bool,
    site_rule: Option<Arc<dyn SiteRule>>,
    /// Set when this node must never be its site's ingress.
    no_ingress: bool,
    /// Set when the members at other sites must read this node directly.
    not_forwarded: bool,
}

impl PeerGroupOptions {
    /// Turns site forwarding on or off. Off by default.
    ///
    /// With it on, this node may pull remote members' broadcasts for its site,
    /// and reads remote members through the site's ingress the
    /// [site rule](Self::with_site_rule) admits. The members of a site agree
    /// on the plan once the application carries each member's
    /// [`local_hint`](PeerGroup::local_hint) to the others.
    ///
    /// The site's ingress for a remote member serves that member's broadcasts
    /// in its place, and can withhold, stall or alter them. Any member the
    /// rule admits can make itself the ingress for any remote member by
    /// choosing its endpoint id, so turn this on only where every member the
    /// rule admits is trusted with that. [`DirectLan`] admits every member
    /// that can receive at an address on the node's network, and behind a NAT
    /// that rewrites inbound source addresses, every member. A reader that a
    /// remote member drops from its own list keeps reading it through its
    /// site's ingress while the ingress lists the reader. A member with site
    /// forwarding off, or [not forwarded](Self::with_forwarded), is never read
    /// through a site's ingress.
    #[must_use]
    pub fn with_site_forwarding(mut self, site_forwarding: bool) -> Self {
        self.site_forwarding = site_forwarding;
        self
    }

    /// Decides who shares this node's site with `rule` instead of [`DirectLan`].
    ///
    /// See [`SiteRule`] for what a rule must uphold.
    #[must_use]
    pub fn with_site_rule(mut self, rule: impl SiteRule) -> Self {
        self.site_rule = Some(Arc::new(rule));
        self
    }

    /// Lets this node be its site's ingress for remote members, or not. On by default.
    ///
    /// The ingress of a remote member pulls its broadcasts once and serves
    /// them to the site. With this off, the node still reads through the
    /// others but never pulls or serves for them, as suits a metered or slow
    /// link.
    #[must_use]
    pub fn with_ingress(mut self, ingress: bool) -> Self {
        self.no_ingress = !ingress;
        self
    }

    /// Lets the members at other sites read this node through their site's ingress, or not. On by default.
    ///
    /// The node says so in its hint. With this off, or with site forwarding
    /// off, no member reads this node through a site's ingress, so no other
    /// member can serve its broadcasts in its place, at the cost of one upload
    /// per reader. The choice holds for the peer group's lifetime: to change
    /// it, create the peer group again, and the other members go by the old
    /// hint until they take the new one.
    #[must_use]
    pub fn with_forwarded(mut self, forwarded: bool) -> Self {
        self.not_forwarded = !forwarded;
        self
    }
}

/// What a peer group's site forwarding plan says now, from [`PeerGroup::site`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SiteView {
    /// This node's site, as the site rule names it.
    pub site: Option<SiteId>,
    /// The members whose hint names this node's site, as far as the site rule admits them.
    pub members: BTreeSet<EndpointId>,
    /// The remote members whose broadcasts this node pulls for its site.
    pub ingress_for: BTreeSet<EndpointId>,
}

/// A peer group on this node: a member list on a group's peer area, as a room keeps one.
///
/// [`Node::peer_group`] creates a peer group at the root of a group's peer
/// area, such as `rooms/abc` on a node that declares `rooms/{group}/{peer}`
/// (see [`PeerArea::per_group`](crate::PeerArea::per_group)), and
/// [`set_members`](Self::set_members) sets its members. Each member may read
/// everything under the root, and publish at its spot,
/// `rooms/abc/<its id>/...`. No other peer may publish under the root,
/// whatever the node's policy grants or a read claims, except the site's
/// ingress with site forwarding on, at the spots of the remote members this
/// node reads through it. [`publish`](Self::publish) publishes a broadcast
/// of this node to the members only.
///
/// Each member's node creates its own peer group with the same root and
/// member list. A node trusts the member list it is given, and does not
/// check it with the other members.
///
/// [`Node::subscribe`] reads a member's path only over the member's own
/// session, over the session of a media relay
/// [trusted](crate::MediaRelayConfig::with_trusted_prefix) for the root, or,
/// with site forwarding on, over the session of the site's ingress for the
/// member. A
/// trusted media relay is also offered this node's publications for the peer
/// group, so it can fan them out to a large group.
///
/// A peer group is not a MoQ group, which is a run of frames in a track. Peer
/// groups are experimental.
///
/// With [site forwarding](PeerGroupOptions::with_site_forwarding), one member
/// at a site pulls each remote member's broadcasts across the uplink and the
/// others read them from it. The members agree on that member from the member
/// list and the hints the application carries between them
/// ([`local_hint`](Self::local_hint), [`apply_hint`](Self::apply_hint)). A
/// [`SiteRule`], [`DirectLan`] by default, decides who shares a site.
///
/// A handle is cheap to clone. The peer group ends when the last handle
/// drops, and its audience then includes nobody. A handle keeps its node
/// alive.
///
/// # Examples
///
/// ```no_run
/// # async fn run(endpoint: iroh::Endpoint, members: Vec<iroh::EndpointId>)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use iroh_live_node::{Node, NodeConfig, Publication};
///
/// let config = NodeConfig::default().with_peer_area("groups/{group}/{peer}".parse()?)?;
/// let node = Node::new(endpoint, config);
/// let group = node.peer_group("groups/party")?;
/// group.set_members(members);
/// // groups/party/<this node's id>/cam, to the members only.
/// let _cam: Publication = group.publish("cam").build()?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct PeerGroup {
    inner: Arc<PeerGroupInner>,
}

/// What every clone of a [`PeerGroup`] shares.
#[derive(derive_more::Debug)]
pub(crate) struct PeerGroupInner {
    id: PeerGroupId,
    root: Path,
    /// Site forwarding, while it is on.
    pub(crate) site: Option<Arc<driver::Site>>,
    #[debug(skip)]
    _driver: Option<AbortOnDropHandle<()>>,
    /// The node the peer group lives on, which publishes into it.
    #[debug(skip)]
    node: Node,
}

impl Drop for PeerGroupInner {
    fn drop(&mut self) {
        // A panic elsewhere may have poisoned the lock. Remove the peer group
        // anyway, or its members would keep their spots and reads.
        let mut state = self
            .node
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.remove_peer_group(self.id);
    }
}

impl PeerGroup {
    /// Returns the peer group's random id.
    #[must_use]
    pub fn id(&self) -> PeerGroupId {
        self.inner.id
    }

    /// Returns the path root the peer group's paths lie under.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// Replaces the member list. Ignores this node's own id.
    ///
    /// Takes effect on every live session at once, as an audience change does.
    pub fn set_members(&self, members: impl IntoIterator<Item = EndpointId>) {
        let shared = &self.inner.node.shared;
        let members: BTreeSet<EndpointId> = members
            .into_iter()
            .filter(|member| *member != shared.id)
            .collect();
        match shared.state.lock() {
            Ok(mut state) => state.set_peer_group_members(self.inner.id, members),
            // A panic elsewhere poisoned the lock. End the peer group rather
            // than leave the old members their spots and reads.
            Err(poisoned) => {
                warn!(root = %self.inner.root, "peer group ended after a poisoned lock");
                poisoned.into_inner().remove_peer_group(self.inner.id);
            }
        }
        if let Some(site) = &self.inner.site {
            site.recheck();
        }
    }

    /// Returns a builder that publishes this node's broadcast `name` to the members only.
    ///
    /// The broadcast goes to `<root>/<this node's id>/<name>`, and takes no
    /// other [audience](PublishBuilder::audience). A media relay sees it only
    /// if it is [trusted](crate::MediaRelayConfig::with_trusted_prefix) for
    /// the root.
    pub fn publish(&self, name: &str) -> PublishBuilder<'_> {
        self.inner.node.publish(name).in_peer_group(self)
    }

    /// Returns the path of `member`'s broadcast `name`, `<root>/<member>/<name>`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] for a name that is empty or holds a
    /// `/`, and with [`Error::InvalidPath`] if it makes no valid path.
    pub fn path_for(&self, member: EndpointId, name: &str) -> Result<Path, Error> {
        spot_path(self.inner.root.as_str(), member, name)
    }

    /// Returns the audience of the peer group's members.
    ///
    /// It follows [`set_members`](Self::set_members), and includes nobody once
    /// the peer group ends.
    #[must_use]
    pub fn audience(&self) -> Audience {
        Audience::PeerGroup(self.inner.id)
    }

    /// Returns this node's hint, as it changes, for the application to carry to the other members.
    ///
    /// Hand it to each other member's [`apply_hint`](Self::apply_hint) over a
    /// channel that authenticates this node as its sender. Empty while site
    /// forwarding is off.
    #[must_use]
    pub fn local_hint(&self) -> n0_watcher::Direct<Vec<u8>> {
        match &self.inner.site {
            Some(site) => site.local_hint.watch(),
            None => n0_watcher::Watchable::new(Vec::new()).watch(),
        }
    }

    /// Takes `member`'s hint, as its [`local_hint`](Self::local_hint) gave it.
    ///
    /// The node trusts the application that the hint came from `member`, as it
    /// trusts the member list. A hint names the member's site and says whether
    /// this node may read the member through its site's ingress, so attribute
    /// each hint to its sender, as rooms do with signed gossip entries: a
    /// forged hint lets the ingress serve the member in its place. The
    /// [site rule](PeerGroupOptions::with_site_rule) decides whom this node
    /// reads through or serves. An empty hint drops the member's, and one this
    /// node refuses as malformed, of an unknown version or dated too far ahead
    /// takes the member's last one out of the plan until a newer one arrives.
    /// Does nothing while site forwarding is off.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidHint`] for a hint that is malformed, of an
    /// unknown version, from a non-member, stale, or dated too far ahead.
    pub fn apply_hint(&self, member: EndpointId, hint: &[u8]) -> Result<(), Error> {
        let Some(site) = &self.inner.site else {
            return Ok(());
        };
        let is_member = {
            let state = self.inner.node.shared.state.lock().expect("poisoned");
            state
                .peer_groups
                .get(&self.inner.id)
                .is_some_and(|peer_group| peer_group.members.contains(&member))
        };
        let applied = match is_member {
            true => site.apply_hint(member, hint),
            false => Err(HintError::NotMember),
        };
        applied.map_err(|source| e!(Error::InvalidHint { source }))
    }

    /// Asks the site rule again after application data it reads changed.
    ///
    /// The node does so itself when addresses, members, hints or connections
    /// change.
    pub fn recheck_sites(&self) {
        if let Some(site) = &self.inner.site {
            site.recheck();
        }
    }

    /// Returns what the site forwarding plan says now, as it changes.
    ///
    /// Stays empty while site forwarding is off.
    #[must_use]
    pub fn site(&self) -> n0_watcher::Direct<SiteView> {
        match &self.inner.site {
            Some(site) => site.view.watch(),
            None => n0_watcher::Watchable::new(SiteView::default()).watch(),
        }
    }
}

/// Creates the peer group at `root`, for [`Node::peer_group_with`].
pub(crate) fn create(
    node: &Node,
    root: Path,
    options: PeerGroupOptions,
) -> Result<PeerGroup, Error> {
    let shared = &node.shared;
    check_path(&root)?;
    // A declaration leaves room for a member's id and a name beneath its roots.
    if !shared.areas.is_group_root(root.as_str()) {
        return Err(e!(Error::NotAGroupPeerArea { root }));
    }
    if options.site_forwarding && shared.media_relay_role {
        return Err(e!(Error::MediaRelayRoleSiteForwarding));
    }
    let prefix: Prefix = root
        .as_str()
        .parse()
        .expect("check_path accepts only valid prefixes");
    // Asks the rule before taking the lock, which a panic in the rule would
    // poison for the whole node.
    let site = options.site_forwarding.then(|| {
        let rule = options.site_rule.unwrap_or_else(|| Arc::new(DirectLan));
        let addr = shared.endpoint.watch_addr().get();
        Arc::new(driver::Site::new(
            rule,
            !options.no_ingress,
            !options.not_forwarded,
            &root,
            &addr,
        ))
    });
    let mut state = shared.state.lock().expect("poisoned");
    if state.closed {
        return Err(e!(Error::ShutDown));
    }
    if let Some((&id, existing)) = state
        .peer_groups
        .iter()
        .find(|(_, existing)| existing.root == root)
    {
        // Only counts the handles: an upgraded one could be the last, and
        // its drop would take the lock this call holds.
        if existing.group.strong_count() > 0 {
            let other = existing.prefix.clone();
            return Err(e!(Error::RootOverlap { root, other }));
        }
        // The last handle is dropping and has not removed its entry yet.
        state.remove_peer_group(id);
    }
    state.check_peer_group_root(&root)?;
    // A random id, so the audience of another node's peer group, or of one
    // that ended, never names this one.
    let id = loop {
        let id = PeerGroupId(rand::random());
        if !state.peer_groups.contains_key(&id) {
            break id;
        }
    };
    let driver = site.as_ref().map(|site| {
        let run = driver::run(
            site.clone(),
            id,
            root.clone(),
            Arc::downgrade(shared),
            Arc::downgrade(&node.tasks),
        );
        let span = info_span!("site", me = %shared.endpoint.id().fmt_short(), %root);
        AbortOnDropHandle::new(tokio::spawn(run.instrument(span)))
    });
    let inner = Arc::new(PeerGroupInner {
        id,
        root: root.clone(),
        site,
        _driver: driver,
        node: node.clone(),
    });
    let entry = PeerGroupEntry {
        root: root.clone(),
        prefix,
        group: Arc::downgrade(&inner),
        members: BTreeSet::new(),
        ended: CancellationToken::new(),
        site: None,
    };
    state.add_peer_group(id, entry);
    info!(%root, site_forwarding = options.site_forwarding, "peer group created");
    if let Some(site) = &inner.site {
        // The driver may have looked before the entry was there.
        site.recheck();
    }
    Ok(PeerGroup { inner })
}
