//! Peer groups: member lists that share a path root.
//!
//! Each member's node creates the peer group with the same root and member
//! list, which this node trusts as given. A member reads everything under the
//! root and publishes under `<root>/<member id>/`. The root is part of the
//! node's ownership domain, so a peer publishes under it only at its own
//! paths, whatever the policy grants. [`Node::subscribe`] reads a path under
//! the root only over the session of the member the path names, or of a
//! media relay [trusted](crate::RelayConfig::trusted_roots) under the root,
//! never through a route another peer or another media relay announced
//! there. Such a media relay is also offered the node's publications in the
//! peer groups under that root, so it can fan them out to large peer groups.
//!
//! A peer group is not a MoQ group, the run of frames in a track. Peer groups
//! are experimental.

#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, sync::Arc};

use iroh::EndpointId;
pub use moq_ext_access::PeerGroupId;
use moq_net::{Path, Prefix};
use n0_error::e;
use tracing::info;

use crate::{
    Audience, Error, LivePaths, Node, PathConvention, PublishBuilder, publish::check_path,
    state::PeerGroupEntry,
};

/// A peer group on this node.
///
/// Cheap to clone. The peer group ends when the last handle drops, and its
/// audience then includes nobody. A handle keeps its node alive.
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

    /// Returns a builder that publishes `name` into this peer group from its node.
    ///
    /// The same as `node.publish(name).to_peer_group(&group)`.
    pub fn publish(&self, name: &str) -> PublishBuilder<'_> {
        self.inner.node.publish(name).to_peer_group(self)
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
            return Err(e!(Error::PeerGroupExists { root }));
        }
        // The last handle is dropping and has not removed its entry yet.
        state.remove_peer_group(id);
    }
    state.check_peer_group_root(&root, &shared.paths.domain())?;
    // Random rather than counted, so the audience of another node's peer
    // group, or of one that ended, never names this one.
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
