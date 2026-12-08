//! Peer groups: members that share a path root, and forward for each other per site.
//!
//! A [`PeerGroup`] names the peers allowed under a path root, and
//! [`PeerGroup::audience`] admits exactly them. With
//! [`PeerGroupOptions::forwarding`] on, members behind one NAT or public
//! address form a site, and each remote broadcast crosses the site's uplink
//! once: one member of the site, picked by rendezvous hashing over signed
//! hints, pulls it and serves the others.
//!
//! A peer group is not a MoQ group, the run of frames in a track.
//!
//! Peer groups are experimental. The member list comes from the application,
//! and this node trusts it as given. The example `custom_group` runs two
//! members in one process, with a channel for the member list and the hints.

mod driver;
mod hint;
mod plan;
mod site;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, Weak},
};

use bytes::Bytes;
use iroh::EndpointId;
pub use moq_ext_access::PeerGroupId;
use moq_net::{Path, Prefix};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watchable;
use tokio::sync::mpsc;
use tracing::{Instrument, debug, info, info_span};

pub use self::hint::HintError;
#[cfg(test)]
pub(crate) use self::hint::{Hint, now_ms};
pub(crate) use self::{hint::Hints, site::SiteId};
use crate::{
    Audience, Error, LivePaths, Node, PathConvention, PathOwnership, Token, node::Shared,
    publish::check_path, state::PeerGroupEntry,
};

/// The path segment under a peer group's root that holds the members' hints.
pub(crate) const HINT_SEGMENT: &str = ".hint";

/// How a peer group behaves on this node.
///
/// The default is a named audience that never forwards, in which each member
/// publishes under its own path, `<root>/<member id>/`.
#[derive(derive_more::Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PeerGroupOptions {
    /// Whether members forward for each other on this node, and read through forwarders.
    pub forwarding: bool,
    /// Whether every member may publish anywhere under the root.
    ///
    /// Off by default: a member publishes only under `<root>/<member id>/`.
    pub open_paths: bool,
    /// The token this node presents on every session the peer group dials.
    ///
    /// A member whose node verifies tokens refuses a dial without one.
    pub token: Option<Token>,
    /// Whether the application carries the hints, in place of the hint tracks.
    ///
    /// Off by default. See [`PeerGroupOptions::with_app_hints`].
    pub app_hints: bool,
    // TODO(groups): `forward_class`, `with_paths` for a convention other
    // than `<root>/<member>/<name>`, a principal authority, and one
    // rendition per site.
}

impl PeerGroupOptions {
    /// Returns these options with forwarding on or off.
    #[must_use]
    pub fn with_forwarding(mut self, forwarding: bool) -> Self {
        self.forwarding = forwarding;
        self
    }

    /// Returns these options with every member allowed to publish anywhere under the root.
    ///
    /// By default a member publishes only under `<root>/<member id>/`, so no
    /// member can announce a path in another member's name.
    #[must_use]
    pub fn with_open_paths(mut self) -> Self {
        self.open_paths = true;
        self
    }

    /// Returns these options with `token` presented on every session the peer group dials.
    ///
    /// The peer group dials the forwarder sessions and the sessions that read
    /// the members' hints. It sets their SETUP path and cost itself. A dial
    /// shares a live session of its kind with the member, or a dial to it in
    /// flight, whatever token that one presents, as
    /// [`ConnectOptions::with_token`](crate::ConnectOptions::with_token)
    /// says, so the token reaches the member only on a session the peer
    /// group opens.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<Token>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Returns these options with the application carrying the hints.
    ///
    /// For an application that reaches every member already, such as over
    /// gossip. The peer group then publishes no hint track and dials no
    /// session only to read the members' hints. The application sends
    /// [`PeerGroup::local_hint`] to the other members, and hands each hint it
    /// receives to [`PeerGroup::apply_hint`].
    #[must_use]
    pub fn with_app_hints(mut self) -> Self {
        self.app_hints = true;
        self
    }
}

/// What this node does for its site in one peer group.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ForwardingPlan {
    /// The members this node shares a site with, by their hints.
    pub site_members: BTreeSet<EndpointId>,
    /// The paths this node is the ingress for in its site.
    pub ingress_paths: BTreeSet<Path>,
    // TODO(groups): `via`, the forwarder each remote path is read through,
    // once `Node::subscribe` waits for the planned route.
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
/// let group = node.peer_group("party", PeerGroupOptions::default().with_forwarding(true))?;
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
    paths: LivePaths,
    options: PeerGroupOptions,
    /// Tells this peer group from a later one with the same root.
    handle: u64,
    #[debug(skip)]
    members: Watchable<BTreeSet<EndpointId>>,
    #[debug(skip)]
    plan: Watchable<ForwardingPlan>,
    /// This node's sealed hint, while the application carries the hints.
    #[debug(skip)]
    local_hint: Watchable<Bytes>,
    /// When the last hint [`PeerGroup::apply_hint`] took from each member was issued.
    #[debug(skip)]
    applied: Mutex<BTreeMap<EndpointId, u64>>,
    /// Hands the hints the application applies to the driver, while it runs.
    #[debug(skip)]
    hint_tx: Option<mpsc::Sender<driver::HintEvent>>,
    #[debug(skip)]
    shared: Weak<Shared>,
    /// Runs the forwarding, while forwarding is on.
    #[debug(skip)]
    _driver: Option<AbortOnDropHandle<()>>,
}

impl Drop for PeerGroupInner {
    fn drop(&mut self) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let Ok(mut state) = shared.state.lock() else {
            return;
        };
        if state.remove_peer_group(self.id, self.handle) {
            info!(root = %self.root, "peer group ended");
        }
    }
}

impl PeerGroup {
    /// Returns the peer group's id, the hash of its root.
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
        let own = self.inner.shared.upgrade().map(|shared| shared.id);
        let members: BTreeSet<EndpointId> = members
            .into_iter()
            .filter(|member| Some(*member) != own)
            .collect();
        if let Some(shared) = self.inner.shared.upgrade() {
            let mut state = shared.state.lock().expect("poisoned");
            state.set_peer_group_members(self.inner.id, members.clone());
        }
        self.inner
            .applied
            .lock()
            .expect("poisoned")
            .retain(|member, _| members.contains(member));
        self.inner.members.set(members).ok();
    }

    /// Returns a watcher over the members, without this node's own id.
    #[must_use]
    pub fn members(&self) -> n0_watcher::Direct<BTreeSet<EndpointId>> {
        self.inner.members.watch()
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
    pub(crate) fn paths(&self) -> &LivePaths {
        &self.inner.paths
    }

    /// Returns the forwarding plan as this node computes it, as it changes.
    ///
    /// It stays empty while forwarding is off.
    #[must_use]
    pub fn forwarding_plan(&self) -> n0_watcher::Direct<ForwardingPlan> {
        self.inner.plan.watch()
    }

    /// Returns a watcher over this node's current hint, to send to the other members.
    ///
    /// Only with [`PeerGroupOptions::with_app_hints`] and forwarding on: the
    /// hint is empty otherwise, and until this node signs its first one. The
    /// node signs a new hint every 30 seconds and when its site changes. Each
    /// hint expires two minutes after it is signed, so send each new one.
    #[must_use]
    pub fn local_hint(&self) -> n0_watcher::Direct<Bytes> {
        self.inner.local_hint.watch()
    }

    /// Checks a hint from another member and uses it. Returns its signer.
    ///
    /// The hint is one that [`local_hint`](Self::local_hint) returned on the
    /// signer's node, and it names its signer. Where the application tells
    /// who sent it, compare the sender with the returned signer. A hint is
    /// signed, so passing on another member's hint does no harm.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidHint`] for a hint that does not decode,
    /// whose signature does not verify, that is for another peer group or
    /// has expired, whose signer is not in the member list, or that is not
    /// newer than the last hint taken from its signer.
    pub fn apply_hint(&self, hint: &[u8]) -> Result<EndpointId, Error> {
        let invalid = |reason| e!(Error::InvalidHint { reason });
        let (signer, signed) = hint::open(hint).map_err(invalid)?;
        if !self.inner.members.get().contains(&signer) {
            return Err(invalid(HintError::NotMember));
        }
        let verified =
            hint::verify(signed, self.inner.id, &signer, hint::now_ms()).map_err(invalid)?;
        {
            let mut applied = self.inner.applied.lock().expect("poisoned");
            if applied
                .get(&signer)
                .is_some_and(|last| *last >= verified.issued_ms)
            {
                return Err(invalid(HintError::Stale));
            }
            applied.insert(signer, verified.issued_ms);
        }
        if let Some(hint_tx) = &self.inner.hint_tx {
            let event = driver::HintEvent::Signed(signer, Bytes::copy_from_slice(signed));
            if hint_tx.try_send(event).is_err() {
                debug!(signer = %signer.fmt_short(), "the hint queue is full, dropping a hint");
            }
        }
        Ok(signer)
    }
}

/// Reports whether `path` lies in the hint subtree of the peer group at `root`.
pub(crate) fn is_hint_path(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .is_some_and(|rest| rest.parts().next() == Some(HINT_SEGMENT))
}

/// Returns the id of the peer group with root `root` and no authority.
pub(crate) fn peer_group_id(root: &Path) -> PeerGroupId {
    peer_group_id_with(root, &NO_AUTHORITY)
}

/// The authority bytes of a peer group without an authority.
const NO_AUTHORITY: [u8; 32] = [0; 32];

/// Returns the id of the peer group with root `root` and the authority with key `authority`.
///
/// The authority is part of the id, so two authorities on one root give two
/// peer groups that never accept each other's hints.
// TODO(groups): the authority option, which passes its key here.
pub(crate) fn peer_group_id_with(root: &Path, authority: &[u8; 32]) -> PeerGroupId {
    let material = [root.as_str().as_bytes(), authority].concat();
    PeerGroupId::from_bytes(blake3::derive_key("iroh-live peer group v1", &material))
}

/// Creates the peer group at `root`, or returns the one that exists, for [`Node::peer_group`].
pub(crate) fn create(
    node: &Node,
    root: Path,
    options: PeerGroupOptions,
) -> Result<PeerGroup, Error> {
    let shared = &node.shared;
    check_root(shared, &root)?;
    check_path(&root)?;
    let prefix: Prefix = root.as_str().parse().map_err(|_| {
        e!(Error::InvalidPath {
            path: root.to_string()
        })
    })?;
    let id = peer_group_id(&root);
    let mut state = shared.state.lock().expect("poisoned");
    if state.closed {
        return Err(e!(Error::ShutDown));
    }
    if let Some(existing) = state.peer_groups.get(&id) {
        if let Some(inner) = existing.group.upgrade() {
            if inner.options != options {
                return Err(e!(Error::PeerGroupExists { root }));
            }
            return Ok(PeerGroup { inner });
        }
        // The last handle is dropping and has not removed its entry yet. Its
        // removal checks the handle, so it leaves the new peer group alone.
        state.peer_groups.remove(&id);
    }
    state.check_peer_group_root(id, &root)?;
    let members = Watchable::new(BTreeSet::new());
    let plan = Watchable::new(ForwardingPlan::default());
    let local_hint = Watchable::new(Bytes::new());
    let handle = state.next_id();
    let mut hint_tx = None;
    let driver = options.forwarding.then(|| {
        let (tx, rx) = mpsc::channel(driver::HINT_QUEUE);
        if options.app_hints {
            hint_tx = Some(tx.clone());
        }
        let driver = driver::Driver {
            shared: Arc::downgrade(shared),
            id,
            root: root.clone(),
            token: options.token.clone(),
            members: members.clone(),
            plan: plan.clone(),
            hints: (tx, rx),
            app_hint: options.app_hints.then(|| local_hint.clone()),
        };
        let span = info_span!("peer_group", root = %root);
        AbortOnDropHandle::new(tokio::spawn(driver.run().instrument(span)))
    });
    let forwarding = options.forwarding;
    let inner = Arc::new(PeerGroupInner {
        id,
        root: root.clone(),
        paths: LivePaths::with_root(prefix),
        options,
        handle,
        members,
        plan,
        local_hint,
        applied: Mutex::default(),
        hint_tx,
        shared: Arc::downgrade(shared),
        _driver: driver,
    });
    state.add_peer_group(
        id,
        PeerGroupEntry::new(root.clone(), handle, &inner.options, &inner),
    );
    info!(%root, forwarding, "peer group created");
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

/// Returns the peer group at `root`, for [`Node::peer_group_at`].
pub(crate) fn at(shared: &Shared, root: &Path) -> Option<PeerGroup> {
    let state = shared.state.lock().expect("poisoned");
    let entry = state.peer_groups.get(&peer_group_id(root))?;
    let inner = entry.group.upgrade()?;
    Some(PeerGroup { inner })
}
