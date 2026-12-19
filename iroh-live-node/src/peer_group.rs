//! Peer groups, see [`PeerGroup`].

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
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    Audience, Error, Node, PublishBuilder, peer_area::spot_path, publish::check_path,
    state::PeerGroupEntry,
};

/// A peer group on this node: a member list on a group's peer area, as a room keeps one.
///
/// [`Node::peer_group`] creates a peer group at the root of a group's peer
/// area, such as `rooms/abc` on a node that declares `rooms/{group}/{peer}`
/// (see [`PeerArea::per_group`](crate::PeerArea::per_group)), and
/// [`set_members`](Self::set_members) sets its members. Each member may read
/// everything under the root, and publish at its spot,
/// `rooms/abc/<its id>/...`. No other peer may publish under the root,
/// whatever the node's policy grants or a read claims.
/// [`publish`](Self::publish) publishes a broadcast of this node to the
/// members only.
///
/// Each member's node creates its own peer group with the same root and
/// member list. A node trusts the member list it is given, and does not
/// check it with the other members.
///
/// [`Node::subscribe`] reads a member's path only over the member's own
/// session, or over the session of a media relay
/// [trusted](crate::MediaRelayConfig::with_trusted_prefix) for the root. A
/// trusted media relay is also offered this node's publications for the peer
/// group, so it can fan them out to a large group.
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
}

/// Creates the peer group at `root`, for [`Node::peer_group`].
pub(crate) fn create(node: &Node, root: Path) -> Result<PeerGroup, Error> {
    let shared = &node.shared;
    check_path(&root)?;
    // A declaration leaves room for a member's id and a name beneath its roots.
    if !shared.areas.is_group_root(root.as_str()) {
        return Err(e!(Error::NotAGroupPeerArea { root }));
    }
    let prefix: Prefix = root
        .as_str()
        .parse()
        .expect("check_path accepts only valid prefixes");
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
    let inner = Arc::new(PeerGroupInner {
        id,
        root: root.clone(),
        node: node.clone(),
    });
    let entry = PeerGroupEntry {
        root: root.clone(),
        prefix,
        group: Arc::downgrade(&inner),
        members: BTreeSet::new(),
        ended: CancellationToken::new(),
    };
    state.add_peer_group(id, entry);
    info!(%root, "peer group created");
    Ok(PeerGroup { inner })
}
