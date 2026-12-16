//! Peer groups, see [`PeerGroup`].

#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, sync::Arc};

use iroh::EndpointId;
use moq_ext_access::PeerGroupId;
use moq_net::{Path, Prefix};
use n0_error::e;
use tracing::info;

use crate::{
    Audience, Error, LivePaths, Node, PathConvention, PublishBuilder, publish::check_path,
    state::PeerGroupEntry,
};

/// A peer group on this node: a member list that shares the paths under a root, as a room or a call keeps one.
///
/// [`Node::peer_group`] creates a peer group at a root such as `rooms/abc`,
/// and [`set_members`](Self::set_members) sets its members. Each member may read
/// everything under the root, and publish at `rooms/abc/<its id>/...`. No
/// other peer may publish under the root, whatever the node's policy grants.
/// [`publish`](Self::publish) publishes a broadcast of this node to the members
/// only, and to the media relays trusted under the root, as described below.
///
/// Each member's node creates its own peer group with the same root and
/// member list. A node trusts the member list it is given, and does not
/// check it with the other members.
///
/// Reads under the root trust fewer links than other reads.
/// [`Node::subscribe`] reads a member's path only over the member's own
/// session, or over the session of a media relay
/// [trusted](crate::MediaRelayConfig::with_trusted_root) under the root. A route that
/// another peer or another media relay announced under the root never serves
/// the read. A trusted media relay is also offered this node's publications
/// for the peer group, so it can fan them out to a large group.
///
/// A peer group is not a MoQ group, which is a run of frames in a track. Peer
/// groups are experimental.
///
/// A handle is cheap to clone. The peer group ends when the last handle
/// drops, and its audience then includes nobody. A handle keeps its node
/// alive.
///
/// # Examples
///
/// ```no_run
/// # fn run(node: iroh_live_node::Node, members: Vec<iroh::EndpointId>)
/// # -> Result<(), iroh_live_node::Error> {
/// use iroh_live_node::Publication;
///
/// let group = node.peer_group("party")?;
/// group.set_members(members);
/// // party/<this node's id>/cam, to the members only.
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
    /// Places a member's broadcasts at `<root>/<member>/<name>`.
    paths: LivePaths,
    /// The node the peer group lives on, which publishes into it.
    #[debug(skip)]
    node: Node,
}

impl Drop for PeerGroupInner {
    fn drop(&mut self) {
        let Ok(mut state) = self.node.shared.state.lock() else {
            return;
        };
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
        let mut state = shared.state.lock().expect("poisoned");
        state.set_peer_group_members(self.inner.id, members);
    }

    /// Returns a builder that publishes this node's broadcast `name` to the members only.
    ///
    /// The broadcast goes to `<root>/<this node's id>/<name>`. A media relay
    /// sees it only if it is
    /// [trusted](crate::MediaRelayConfig::with_trusted_root) under the root.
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
        self.inner.paths.path_for(member, name)
    }

    /// Returns the audience of the peer group's members.
    ///
    /// It follows [`set_members`](Self::set_members), and includes nobody once
    /// the peer group ends.
    #[must_use]
    pub fn audience(&self) -> Audience {
        Audience::PeerGroup(self.inner.id)
    }

    /// Returns the convention that places members' broadcasts under the root.
    pub(crate) fn paths(&self) -> &LivePaths {
        &self.inner.paths
    }
}

/// Creates the peer group at `root`, for [`Node::peer_group`].
pub(crate) fn create(node: &Node, root: Path) -> Result<PeerGroup, Error> {
    let shared = &node.shared;
    check_path(&root)?;
    let prefix: Prefix = root
        .as_str()
        .parse()
        .expect("check_path accepts only valid prefixes");
    let paths = LivePaths::with_root(prefix);
    // Refuses a root that leaves no room for a member's id and a name.
    paths.path_for(node.id(), "name")?;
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
            let other = existing.paths.root().clone();
            return Err(e!(Error::RootOverlap { root, other }));
        }
        // The last handle is dropping and has not removed its entry yet.
        state.remove_peer_group(id);
    }
    state.check_peer_group_root(&root, &shared.paths.domain())?;
    // A random id, so the audience of another node's peer group, or of one
    // that ended, never names this one.
    let id = loop {
        let id = PeerGroupId(rand::random());
        if !state.peer_groups.contains_key(&id) {
            break id;
        }
    };
    let inner = Arc::new(PeerGroupInner {
        id,
        root: root.clone(),
        paths: paths.clone(),
        node: node.clone(),
    });
    let entry = PeerGroupEntry {
        root: root.clone(),
        paths,
        group: Arc::downgrade(&inner),
        members: BTreeSet::new(),
    };
    state.add_peer_group(id, entry);
    info!(%root, "peer group created");
    Ok(PeerGroup { inner })
}
