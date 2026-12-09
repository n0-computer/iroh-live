//! Peer groups: member lists that share a path root.
//!
//! A [`PeerGroup`] names the peers allowed under a path root, and
//! [`PeerGroup::audience`] admits exactly them. Each member's node creates
//! the peer group with the same root and the same member list. A member
//! reads everything under the root, and publishes under
//! `<root>/<member id>/`. Under the root the peer group decides alone what a
//! peer may publish, whatever the node's policy grants there; a policy grant
//! above the root still reaches beneath it.
//!
//! A peer group is not a MoQ group, the run of frames in a track.
//!
//! Peer groups are experimental. The member list comes from the
//! application, and this node trusts it as given.

#[cfg(test)]
mod tests;

use std::{
    collections::BTreeSet,
    sync::{Arc, Weak},
};

use iroh::EndpointId;
pub use moq_ext_access::PeerGroupId;
use moq_net::{Path, Prefix};
use n0_error::e;
use tracing::info;

use crate::{
    Audience, Error, LivePaths, Node, PathConvention, PathOwnership, node::Shared,
    publish::check_path, state::PeerGroupEntry,
};

/// How a peer group behaves on this node.
///
/// The default is a named audience in which each member publishes under its
/// own path, `<root>/<member id>/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PeerGroupOptions {
    /// Whether every member may publish anywhere under the root.
    ///
    /// Off by default: a member publishes only under `<root>/<member id>/`.
    pub open_paths: bool,
}

impl PeerGroupOptions {
    /// Returns these options with every member allowed to publish anywhere under the root.
    ///
    /// By default a member publishes only under `<root>/<member id>/`, so no
    /// member can announce a path in another member's name, as long as the
    /// node's policy grants nothing above the root.
    #[must_use]
    pub fn with_open_paths(mut self) -> Self {
        self.open_paths = true;
        self
    }
}

/// A peer group on this node.
///
/// Cheap to clone. The peer group ends when the last handle drops, and its
/// audience then admits nobody.
///
/// # Examples
///
/// ```no_run
/// # fn run(node: iroh_live_node::Node, members: Vec<iroh::EndpointId>)
/// # -> Result<(), iroh_live_node::Error> {
/// use iroh_live_node::{Publication, peer_group::PeerGroupOptions};
///
/// let group = node.peer_group("party", PeerGroupOptions::default())?;
/// group.set_members(members);
/// // party/<this node's id>/cam, to the members only.
/// let _cam: Publication = node.publish("cam").to_peer_group(&group).build()?;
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
    paths: Arc<LivePaths>,
    options: PeerGroupOptions,
    #[debug(skip)]
    shared: Weak<Shared>,
}

impl Drop for PeerGroupInner {
    fn drop(&mut self) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let Ok(mut state) = shared.state.lock() else {
            return;
        };
        state.remove_peer_group(self.id);
    }
}

impl PeerGroup {
    /// Returns the peer group's id, which no other peer group on this node ever takes.
    #[must_use]
    pub fn id(&self) -> PeerGroupId {
        self.inner.id
    }

    /// Returns the path root the peer group's paths lie under.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// Returns the options the peer group was created with.
    #[must_use]
    pub fn options(&self) -> &PeerGroupOptions {
        &self.inner.options
    }

    /// Replaces the member list. Ignores this node's own id.
    ///
    /// Takes effect on every live session at once, as an audience change does.
    pub fn set_members(&self, members: impl IntoIterator<Item = EndpointId>) {
        let Some(shared) = self.inner.shared.upgrade() else {
            return;
        };
        let members: BTreeSet<EndpointId> = members
            .into_iter()
            .filter(|member| *member != shared.id)
            .collect();
        let mut state = shared.state.lock().expect("poisoned");
        state.set_peer_group_members(self.inner.id, members);
    }

    /// Returns the path of `member`'s broadcast `name`, `<root>/<member>/<name>`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] for a name that is empty or holds a
    /// `/`.
    pub fn path_for(&self, member: EndpointId, name: &str) -> Result<Path, Error> {
        crate::publish::check_name(name)?;
        self.inner.paths.path_for(member, name)
    }

    /// Returns the audience of the peer group's members.
    ///
    /// It names the peer group by its id, and the node looks up the members,
    /// so it follows [`set_members`](Self::set_members). Once the peer group
    /// ends, the audience admits nobody. [`PublishBuilder::to_peer_group`]
    /// sets it together with the peer group's paths.
    ///
    /// [`PublishBuilder::to_peer_group`]: crate::PublishBuilder::to_peer_group
    #[must_use]
    pub fn audience(&self) -> Audience {
        Audience::PeerGroup(self.inner.id)
    }

    /// Returns the convention that places members' broadcasts under the root.
    pub(crate) fn paths(&self) -> &Arc<LivePaths> {
        &self.inner.paths
    }
}

/// Creates the peer group at `root`, for [`Node::peer_group`].
pub(crate) fn create(
    node: &Node,
    root: Path,
    options: PeerGroupOptions,
) -> Result<PeerGroup, Error> {
    let shared = &node.shared;
    check_root(shared, &root)?;
    check_path(&root)?;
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
            return Err(e!(Error::PeerGroupExists { root }));
        }
        // The last handle is dropping and has not removed its entry yet.
        state.remove_peer_group(id);
    }
    state.check_peer_group_root(&root)?;
    let id = PeerGroupId(state.next_id());
    let paths = Arc::new(LivePaths::with_root(prefix));
    let inner = Arc::new(PeerGroupInner {
        id,
        root: root.clone(),
        paths: paths.clone(),
        options,
        shared: Arc::downgrade(shared),
    });
    let entry = PeerGroupEntry {
        root: root.clone(),
        paths,
        group: Arc::downgrade(&inner),
        members: BTreeSet::new(),
        open_paths: inner.options.open_paths,
    };
    state.add_peer_group(id, entry);
    info!(%root, "peer group created");
    Ok(PeerGroup { inner })
}

/// Refuses a root that would overlap the node's own convention.
///
/// The empty root covers every path. Otherwise the root may neither cover
/// nor lie inside the [`domain`](PathOwnership::domain) of the node's
/// convention, such as `live` or `live/<id>` under the default one: a
/// member's grant there would cross the convention's.
fn check_root(shared: &Shared, root: &Path) -> Result<(), Error> {
    let refuse = |reason| {
        Err(e!(Error::ReservedPath {
            path: root.clone(),
            reason
        }))
    };
    if root.is_empty() {
        return refuse("a peer group at the empty root would cover every path");
    }
    let domain = shared.paths.domain();
    if domain.iter().any(|area| area.overlaps(root.as_str())) {
        return refuse("the node's path convention places broadcasts there");
    }
    Ok(())
}
