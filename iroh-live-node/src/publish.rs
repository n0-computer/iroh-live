//! Publications: a broadcast created at a path in the route table, for an audience.

use std::{
    collections::BTreeSet,
    fmt,
    sync::{Arc, Weak},
    time::Instant,
};

use iroh::EndpointId;
use moq_ext_json::ValueWriter;
use moq_net::{
    Path, Prefix, broadcast,
    origin::{self, RouteOptions},
};
use n0_error::{AnyError, e};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watcher;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, debug_span, info};

use crate::{
    BroadcastTicket, Error, LivePaths, Node, PathConvention, PeerGroupId,
    node::Shared,
    peer_group::PeerGroup,
    state::{PublicationEntry, State},
};

/// Who may see a publication.
///
/// See [`moq_ext_access::Audience`].
pub type Audience = moq_ext_access::Audience<EndpointId>;

/// An [`Audience`] as the registry keeps it: the current set, not its watcher.
pub(crate) type ResolvedAudience = moq_ext_access::ResolvedAudience<EndpointId>;

/// A builder for a single publication, from [`Node::publish`] or [`Node::publish_at`].
///
/// By default the broadcast goes to `live/<this node's id>/<name>`, or
/// wherever the node's [convention](crate::NodeConfig::paths) puts the name.
/// Its audience is then [`Audience::Granted`]: every session whose grant
/// covers the path sees it, attached media relays included.
///
/// # Examples
///
/// ```no_run
/// # fn run(node: iroh_live_node::Node, viewer: iroh::EndpointId)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use iroh_live_node::{Publication, moq_net::broadcast};
///
/// // live/<this node's id>/preview, to one peer only.
/// let preview: Publication<broadcast::Producer> =
///     node.publish("preview").to_peers([viewer]).build()?;
/// // Exactly this path, such as a space a token grants.
/// let shared: Publication = node.publish_at("spaces/alice/bob/cam").build()?;
/// # drop((preview, shared));
/// # Ok(())
/// # }
/// ```
#[must_use = "a publish builder does nothing until built"]
#[derive(derive_more::Debug)]
pub struct PublishBuilder<'a> {
    #[debug(skip)]
    node: &'a Node,
    place: Place,
    audience: Audience,
    /// The paths of the peer group last chosen as the audience, which then place the name.
    peer_group: Option<LivePaths>,
}

/// Where a [`PublishBuilder`] puts its broadcast.
#[derive(Debug)]
enum Place {
    /// A name, for the node's convention to place.
    Named(String),
    /// Exactly this path, or the error from parsing it.
    At(Result<Path, Error>),
}

impl<'a> PublishBuilder<'a> {
    /// Returns a builder that places `name` with the node's convention.
    pub(crate) fn named(node: &'a Node, name: &str) -> Self {
        Self {
            node,
            place: Place::Named(name.to_owned()),
            audience: Audience::Granted,
            peer_group: None,
        }
    }

    /// Returns a builder that publishes at exactly `path`.
    pub(crate) fn at(node: &'a Node, path: Result<Path, Error>) -> Self {
        Self {
            node,
            place: Place::At(path),
            audience: Audience::Granted,
            peer_group: None,
        }
    }

    /// Shows the broadcast only to `peers`.
    ///
    /// The node never offers it to a media relay, which would forward it to
    /// anyone. Do not put a media relay's endpoint id in the set either, see
    /// [`Audience::Peers`].
    pub fn to_peers(self, peers: impl IntoIterator<Item = EndpointId>) -> Self {
        self.audience(Audience::peers(peers))
    }

    /// Publishes into `peer_group` at `<root>/<this node's id>/<name>`, for its members only.
    ///
    /// A media relay sees the publication only if it is
    /// [trusted](crate::MediaRelayConfig::trusted_roots) under the peer group's
    /// root.
    ///
    /// The audience set last decides where a name goes. A later
    /// [`to_peers`](Self::to_peers) or [`audience`](Self::audience) replaces
    /// the peer group, and the node's convention places the name again. On a
    /// [`publish_at`](Node::publish_at) builder the path must lie under the
    /// peer group's root.
    pub fn to_peer_group(self, peer_group: &PeerGroup) -> Self {
        let mut builder = self.audience(peer_group.audience());
        builder.peer_group = Some(peer_group.paths().clone());
        builder
    }

    /// Shows the broadcast to `audience`, such as a set the caller keeps changing.
    ///
    /// Replaces an earlier [`to_peer_group`](Self::to_peer_group), so a name
    /// goes where the node's convention puts it.
    pub fn audience(mut self, audience: Audience) -> Self {
        self.audience = audience;
        self.peer_group = None;
        self
    }

    /// Publishes, building `B` from the broadcast before anyone can see it.
    ///
    /// `B` is a `LocalBroadcast`, the `broadcast::Producer` itself, or any
    /// type that builds from the producer. The type is usually named on the
    /// binding: `let p: Publication<LocalBroadcast> = node.publish("cam").build()?`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] for a name that is empty or holds a
    /// `/`, [`Error::AlreadyPublished`] if another publication has the path,
    /// [`Error::InvalidPath`] or [`Error::Moq`] for a path that cannot be
    /// published, [`Error::PeerGroupMismatch`] if the path and a peer group
    /// audience do not match, [`Error::Fill`] if `B` cannot be built, and
    /// [`Error::ShutDown`] once the node has shut down.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn build<B>(self) -> Result<Publication<B>, Error>
    where
        B: TryFrom<broadcast::Producer, Error: std::error::Error + Send + Sync + 'static>,
    {
        self.build_with(|producer| B::try_from(producer.clone()))
    }

    /// Publishes, running `fill` on the broadcast before anyone can see it.
    ///
    /// What `fill` returns becomes the publication's body, which
    /// [`Publication::broadcast`] returns. Readers find the broadcast only
    /// after `fill` returns, so create the tracks they need first in `fill`,
    /// such as a catalog. `fill` runs outside the node's lock and may call
    /// back into the node.
    ///
    /// # Errors
    ///
    /// As [`build`](Self::build), and with the error `fill` returns, which
    /// closes the broadcast.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn build_with<T, E>(
        self,
        fill: impl FnOnce(&broadcast::Producer) -> Result<T, E>,
    ) -> Result<Publication<T>, Error>
    where
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let node = self.node;
        let path = match self.place {
            Place::At(path) => path?,
            Place::Named(name) => {
                check_name(&name)?;
                match &self.peer_group {
                    Some(paths) => paths.path_for(node.id(), &name)?,
                    None => node.shared.paths.path_for(node.id(), &name)?,
                }
            }
        };
        node.warn_if_unreachable(&path);
        let (core, body) = publish(&node.shared, path, self.audience, fill)?;
        Ok(Publication {
            inner: Arc::new(Owned { core, body }),
        })
    }

    /// Publishes a broadcast with a single track, `track`, that holds the latest value.
    ///
    /// Each [`update`](ValueWriter::update) replaces the value, and a late
    /// reader gets the current one at once. Readers open the track with
    /// [`Subscription::value_track`](crate::Subscription::value_track). To put
    /// the track next to others, call [`ValueWriter::new`] in
    /// [`build_with`](Self::build_with)'s fill.
    ///
    /// # Errors
    ///
    /// As [`build`](Self::build).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(node: iroh_live_node::Node) -> Result<(), Box<dyn std::error::Error>> {
    /// let publication = node.publish("control").build_value::<u64>("latency")?;
    /// publication.broadcast().update(&150)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn build_value<T: Serialize>(
        self,
        track: &str,
    ) -> Result<Publication<ValueWriter<T>>, Error> {
        self.build_with(|broadcast| ValueWriter::new(broadcast, track))
    }
}

/// Refuses a broadcast name that is empty or holds a `/`.
pub(crate) fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.contains('/') {
        return Err(e!(Error::InvalidName {
            name: name.to_owned()
        }));
    }
    Ok(())
}

/// A published broadcast, and the body it was built into.
///
/// The body is the value [`PublishBuilder::build`] made from the broadcast,
/// such as the `broadcast::Producer` itself. The last clone to drop
/// unpublishes the broadcast, so `let _ = node.publish("cam").build::<B>()?`
/// unpublishes at once. It also ends with [`unpublish`](Self::unpublish),
/// when its broadcast closes, and when the node shuts down. Cheap to clone.
///
/// # Examples
///
/// ```no_run
/// # fn run(node: iroh_live_node::Node, peer: iroh::EndpointId)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use iroh_live_node::{Audience, Publication};
///
/// // Published at live/<this node's id>/studio while `publication` lives.
/// let publication: Publication = node.publish("studio").build()?;
/// let _track = publication
///     .broadcast()
///     .create_track("video", None)
///     .ok_or("the track exists")?;
/// // Show it to one peer only.
/// publication.set_audience(Audience::peers([peer]))?;
/// println!("{}", publication.ticket());
/// # Ok(())
/// # }
/// ```
#[must_use = "dropping the last handle unpublishes the broadcast"]
pub struct Publication<B = broadcast::Producer> {
    inner: Arc<Owned<B>>,
}

/// What every clone of a [`Publication`] shares: the publication and its body.
///
/// Dropping it unpublishes, so only the handles may hold it.
struct Owned<B> {
    core: Arc<Core>,
    body: B,
}

impl<B> Drop for Owned<B> {
    fn drop(&mut self) {
        if self.core.is_withdrawn() {
            return;
        }
        // A publication that lived for a moment most likely lost its handle to `let _ =`.
        let lived = self.core.published_at.elapsed();
        debug!(path = %self.core.path, ?lived, "the last handle dropped");
        self.core.unpublish();
    }
}

/// The parts of a publication that do not keep it published.
///
/// A [`WeakPublication`] holds them too.
#[derive(derive_more::Debug)]
struct Core {
    id: u64,
    /// The id of the node that published.
    publisher: EndpointId,
    path: Path,
    #[debug(skip)]
    shared: Weak<Shared>,
    #[debug(skip)]
    withdrawn: CancellationToken,
    published_at: Instant,
}

impl Core {
    fn ticket(&self) -> BroadcastTicket {
        BroadcastTicket::at(self.publisher, self.path.clone())
    }

    fn is_withdrawn(&self) -> bool {
        self.withdrawn.is_cancelled()
    }

    fn unpublish(&self) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        // A panic elsewhere may have poisoned the lock, and this runs in a drop.
        let Ok(mut state) = shared.state.lock() else {
            return;
        };
        if let Some(entry) = state.remove_publication(self.id) {
            info!(path = %entry.path, "unpublished");
        }
    }
}

impl<B> Clone for Publication<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<B> fmt::Debug for Publication<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Publication")
            .field("path", &self.inner.core.path)
            .field("withdrawn", &self.is_withdrawn())
            .finish_non_exhaustive()
    }
}

impl<B> Publication<B> {
    /// Returns the path the broadcast is published at.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.core.path
    }

    /// Returns the ticket that names this publication.
    ///
    /// It holds the node's endpoint id and the path.
    #[must_use]
    pub fn ticket(&self) -> BroadcastTicket {
        self.inner.core.ticket()
    }

    /// Returns the body, the value the broadcast was built into.
    ///
    /// For a `Publication<broadcast::Producer>`, the broadcast to fill:
    /// tracks created there are what peers read.
    #[must_use]
    pub fn broadcast(&self) -> &B {
        &self.inner.body
    }

    /// Waits until the publication is withdrawn.
    ///
    /// Cancellation safe: dropping the future loses nothing.
    pub async fn withdrawn(&self) {
        self.inner.core.withdrawn.cancelled().await;
    }

    /// Reports whether the publication has been withdrawn.
    #[must_use]
    pub fn is_withdrawn(&self) -> bool {
        self.inner.core.is_withdrawn()
    }

    /// Changes who may see the publication.
    ///
    /// Takes effect on every live session at once: a peer that may no longer
    /// see it loses the path, and what it reads there ends with
    /// [`moq_net::StreamError::Unauthorized`]. Does nothing once withdrawn.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::PeerGroupMismatch`] when the path and the
    /// audience do not match: a path under a peer group's root takes only
    /// that peer group's audience, and a peer group's audience only a path
    /// under its root. The audience then stays as it was.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn set_audience(&self, audience: Audience) -> Result<(), Error> {
        let core = &self.inner.core;
        let Some(shared) = core.shared.upgrade() else {
            return Ok(());
        };
        let mut state = shared.state.lock().expect("poisoned");
        let Some(entry) = state.publications.get(&core.id) else {
            return Ok(());
        };
        check_peer_group_audience(&state, &entry.path, &audience)?;
        let Some(entry) = state.publications.get_mut(&core.id) else {
            return Ok(());
        };
        entry.audience_generation += 1;
        entry.peers_task = peers_task(
            &audience,
            core.id,
            entry.audience_generation,
            &entry.path,
            &core.shared,
        );
        entry.peer_group = peer_group_of(&audience);
        let audience = state.audience_kind(&audience);
        state.set_audience(core.id, audience);
        Ok(())
    }

    /// Withdraws the publication from every link and from the route table.
    ///
    /// Peers lose the path, and what they read there ends with
    /// [`moq_net::StreamError::Unauthorized`]. The broadcast stays open for whoever
    /// holds it, unannounced.
    pub fn unpublish(&self) {
        self.inner.core.unpublish();
    }

    /// Returns a reference that does not keep the publication published.
    pub fn downgrade(&self) -> WeakPublication {
        WeakPublication {
            core: self.inner.core.clone(),
        }
    }
}

/// A reference to a [`Publication`] that does not keep it published.
///
/// Returned by [`Publication::downgrade`].
#[derive(Debug, Clone)]
pub struct WeakPublication {
    core: Arc<Core>,
}

impl WeakPublication {
    /// Waits until the publication is withdrawn.
    ///
    /// Cancellation safe: dropping the future loses nothing.
    pub async fn withdrawn(&self) {
        self.core.withdrawn.cancelled().await;
    }

    /// Reports whether the publication has been withdrawn.
    #[must_use]
    pub fn is_withdrawn(&self) -> bool {
        self.core.is_withdrawn()
    }
}

/// Returns a task that re-authorizes the node's links as a `Peers` set changes.
///
/// `None` for any other audience. A `PeerGroup` audience follows the member
/// list in the node's registry, which needs no task. Holds the node weakly,
/// since the task lives in the state it updates. `generation` is the
/// publication's audience generation the task was started for.
fn peers_task(
    audience: &Audience,
    id: u64,
    generation: u64,
    path: &Path,
    shared: &Weak<Shared>,
) -> Option<AbortOnDropHandle<()>> {
    let Audience::Peers(set) = audience else {
        return None;
    };
    let set = set.clone();
    let shared = shared.clone();
    let span = debug_span!("audience", %path, generation);
    let task = async move {
        let mut peers = set.watch();
        // Applied once up front too, for a change made while publishing.
        let mut current = peers.get();
        loop {
            {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let mut state = shared.state.lock().expect("poisoned");
                if !apply_peers(&mut state, id, generation, current) {
                    return;
                }
            }
            // This task holds `set`, so the watcher stays connected.
            let Ok(next) = peers.updated().await else {
                return;
            };
            current = next;
        }
    };
    Some(AbortOnDropHandle::new(tokio::spawn(task.instrument(span))))
}

/// Sets publication `id`'s audience to `peers`, for the peers task of `generation`.
///
/// Returns `false`, and changes nothing, once the publication is gone or a
/// later [`Publication::set_audience`] replaced that task. The task then
/// ends: it may have been aborted while it waited on the lock.
fn apply_peers(state: &mut State, id: u64, generation: u64, peers: BTreeSet<EndpointId>) -> bool {
    let Some(entry) = state.publications.get(&id) else {
        return false;
    };
    if entry.audience_generation != generation {
        debug!(path = %entry.path, generation, "audience replaced, peers task ends");
        return false;
    }
    debug!(path = %entry.path, generation, peers = peers.len(), "audience peers set");
    state.set_audience(id, ResolvedAudience::Peers(peers));
    true
}

/// Publishes a broadcast at `path`, for [`PublishBuilder::build_with`].
///
/// Creates the broadcast and runs `fill` before taking the node's lock, so a
/// fill that panics or calls back into the node cannot poison or deadlock
/// it. The broadcast stays unannounced until, under the lock, every link
/// is authorized for it.
fn publish<T, E>(
    shared: &Arc<Shared>,
    path: Path,
    audience: Audience,
    fill: impl FnOnce(&broadcast::Producer) -> Result<T, E>,
) -> Result<(Arc<Core>, T), Error>
where
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    check_path(&path)?;
    if shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let (publication, filled) = filled_route(shared, &path, fill)?;
    // Ends the broadcast `fill` may have spawned work on, if it is not published.
    let refuse = |err: Error| {
        publication.broadcast().close();
        Err(err)
    };
    let weak = Arc::downgrade(shared);
    let mut state = shared.state.lock().expect("poisoned");
    if state.closed {
        return refuse(e!(Error::ShutDown));
    }
    if let Err(err) = free_path(&mut state, &path) {
        return refuse(err);
    }
    // Checked under the lock, so a peer group created meanwhile counts.
    if let Err(err) = check_peer_group_audience(&state, &path, &audience) {
        return refuse(err);
    }
    let broadcast = publication.broadcast().clone();
    let id = state.next_id();
    let closed_task = unpublish_when_closed(broadcast.consume(), weak.clone(), id, path.clone());
    let withdrawn = CancellationToken::new();
    // Every link is re-authorized for the publication before it is announced.
    // A grant's prefix covers its subtree, so a link that sees a parent path
    // would otherwise see a hidden child's announcement until its grant
    // narrows. A grant that names a path not announced yet shows nothing.
    let audience_kind = state.audience_kind(&audience);
    state.add_publication(
        id,
        PublicationEntry {
            path: path.clone(),
            publication,
            audience: audience_kind,
            peer_group: peer_group_of(&audience),
            peers_task: peers_task(&audience, id, 0, &path, &weak),
            audience_generation: 0,
            _closed_task: AbortOnDropHandle::new(closed_task),
            withdrawn: withdrawn.clone(),
        },
    );
    // Announced under the lock, so no link learns of the path before the
    // table has it.
    if let Err(source) = state.publications[&id].publication.announce() {
        drop(state.remove_publication(id));
        broadcast.close();
        return Err(e!(Error::Moq { source }));
    }
    info!(%path, ?audience, "published");
    let core = Arc::new(Core {
        id,
        publisher: shared.id,
        path,
        shared: weak,
        withdrawn,
        published_at: Instant::now(),
    });
    Ok((core, filled))
}

/// Routes `path` in the node's table, hidden, and runs `fill` on its broadcast.
///
/// Filled before the announcement, so no reader finds the broadcast without
/// the tracks `fill` creates. Closes the broadcast if `fill` fails.
fn filled_route<T, E>(
    shared: &Shared,
    path: &Path,
    fill: impl FnOnce(&broadcast::Producer) -> Result<T, E>,
) -> Result<(origin::Route, T), Error>
where
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let publication = shared
        .table
        .route(path.clone(), RouteOptions::hidden())
        .map_err(|source| e!(Error::Moq { source }))?;
    match fill(publication.broadcast()) {
        Ok(filled) => Ok((publication, filled)),
        Err(err) => {
            publication.broadcast().close();
            Err(e!(Error::Fill {
                source: Arc::new(AnyError::from_std_box(err.into()))
            }))
        }
    }
}

/// Frees `path` for a new publication, or fails if a live one holds it.
fn free_path(state: &mut State, path: &Path) -> Result<(), Error> {
    if let Some(existing) = state.publication_at(path) {
        // An ended broadcast's closed task may not have run yet. Not a clash.
        let entry = &state.publications[&existing];
        if !entry.publication.broadcast().consume().is_closed() {
            return Err(e!(Error::AlreadyPublished { path: path.clone() }));
        }
        state.remove_publication(existing);
    }
    Ok(())
}

/// Spawns the task that removes publication `id` once its broadcast closes.
fn unpublish_when_closed(
    consumer: broadcast::Consumer,
    shared: Weak<Shared>,
    id: u64,
    path: Path,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        consumer.closed().await;
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let removed = shared
            .state
            .lock()
            .expect("poisoned")
            .remove_publication(id);
        if removed.is_some() {
            info!(%path, "broadcast ended, unpublished");
        }
    })
}

/// Returns the peer group `audience` names, if any.
fn peer_group_of(audience: &Audience) -> Option<PeerGroupId> {
    match audience {
        Audience::PeerGroup(id) => Some(*id),
        _ => None,
    }
}

/// Refuses a publication whose path and peer group audience do not match.
fn check_peer_group_audience(state: &State, path: &Path, audience: &Audience) -> Result<(), Error> {
    let under = state.peer_group_at(path);
    let fits = match (under, audience) {
        (None, Audience::PeerGroup(_)) => false,
        (None, _) => true,
        (Some((id, _)), audience) => matches!(audience, Audience::PeerGroup(of) if *of == id),
    };
    match fits {
        true => Ok(()),
        false => Err(e!(Error::PeerGroupMismatch {
            path: path.clone(),
            root: under.map(|(_, peer_group)| peer_group.root.clone())
        })),
    }
}

/// Refuses a path that is empty or that is no grant prefix.
///
/// moq grants have no escape for `*`, so a segment that holds one cannot be
/// granted, and neither can a path with more segments than a prefix takes.
pub(crate) fn check_path(path: &Path) -> Result<(), Error> {
    if path.is_empty() || path.as_str().parse::<Prefix>().is_err() {
        return Err(e!(Error::InvalidPath {
            path: path.as_str().to_owned()
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;
    use n0_watcher::Watcher;

    use super::*;
    use crate::NodeConfig;

    async fn node(config: NodeConfig) -> Node {
        Node::new(crate::test_util::endpoint().await, config)
    }

    /// Returns the audience the registry keeps for the publication at `path`.
    fn audience_at(node: &Node, path: &Path) -> Option<ResolvedAudience> {
        let state = node.shared.state.lock().expect("poisoned");
        let id = state.publication_at(path)?;
        Some(state.publications[&id].audience.clone())
    }

    /// Returns the peer group the publication at `path` is shown to, if any.
    fn peer_group_at(node: &Node, path: &Path) -> Option<PeerGroupId> {
        let state = node.shared.state.lock().expect("poisoned");
        let id = state.publication_at(path)?;
        state.publications[&id].peer_group
    }

    #[test]
    fn check_path_refuses_empty_and_wildcard_paths() {
        let check = |path: &str| check_path(&Path::new(path).expect("a path"));
        assert!(check("live/alice/cam").is_ok());
        assert!(matches!(check(""), Err(Error::InvalidPath { .. })));
        assert!(matches!(
            check("live/*/cam"),
            Err(Error::InvalidPath { .. })
        ));
        assert!(matches!(check("live/**"), Err(Error::InvalidPath { .. })));
        assert!(matches!(
            check("live/a*b/cam"),
            Err(Error::InvalidPath { .. })
        ));
    }

    #[tokio::test]
    async fn publish_places_the_name_with_the_nodes_convention_for_everyone() {
        let node = node(NodeConfig::default()).await;
        let cam: Publication = node.publish("cam").build().expect("publish");
        assert_eq!(cam.path().as_str(), format!("live/{}/cam", node.id()));
        assert_eq!(
            audience_at(&node, cam.path()),
            Some(ResolvedAudience::Granted)
        );
        assert_eq!(cam.ticket().publisher(), node.id());
        assert_eq!(cam.ticket().path(), cam.path());
        assert_eq!(
            node.ticket_for(node.id(), "cam").expect("a ticket"),
            cam.ticket()
        );
        node.shutdown().await;
    }

    #[tokio::test]
    async fn publish_at_places_exactly_its_path() {
        let node = node(NodeConfig::default()).await;
        let exact: Publication = node
            .publish_at("spaces/alice/bob/cam")
            .build()
            .expect("publish");
        assert_eq!(exact.path().as_str(), "spaces/alice/bob/cam");
        node.shutdown().await;
    }

    #[tokio::test]
    async fn to_peers_limits_the_audience() {
        let node = node(NodeConfig::default()).await;
        let viewer = SecretKey::generate().public();
        let preview: Publication = node
            .publish("preview")
            .to_peers([viewer])
            .build()
            .expect("publish");
        assert_eq!(
            audience_at(&node, preview.path()),
            Some(ResolvedAudience::Peers(BTreeSet::from([viewer])))
        );
        node.shutdown().await;
    }

    /// The audience chosen last places a name: a peer group's root, or the node's convention.
    #[tokio::test]
    async fn the_last_audience_places_the_name() {
        let node = node(NodeConfig::default()).await;
        let (first, second) = (
            node.peer_group("first").expect("a peer group"),
            node.peer_group("second").expect("a peer group"),
        );
        let in_second: Publication = node
            .publish("cam")
            .to_peer_group(&first)
            .to_peer_group(&second)
            .build()
            .expect("publish");
        assert_eq!(
            in_second.path(),
            &second.path_for(node.id(), "cam").unwrap()
        );
        assert_eq!(peer_group_at(&node, in_second.path()), Some(second.id()));

        let viewer = SecretKey::generate().public();
        let to_viewer: Publication = node
            .publish("cam")
            .to_peer_group(&first)
            .to_peers([viewer])
            .build()
            .expect("publish");
        assert_eq!(to_viewer.path().as_str(), format!("live/{}/cam", node.id()));
        assert_eq!(peer_group_at(&node, to_viewer.path()), None);
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_peer_group_publishes_as_the_builder_does() {
        let node = node(NodeConfig::default()).await;
        let group = node.peer_group("party").expect("a peer group");
        let cam: Publication = group.publish("cam").build().expect("publish");
        let path = cam.path().clone();
        drop(cam);
        let again: Publication = node
            .publish("cam")
            .to_peer_group(&group)
            .build()
            .expect("publish");
        assert_eq!(again.path(), &path);
        assert_eq!(path, group.path_for(node.id(), "cam").unwrap());
        assert_eq!(peer_group_at(&node, &path), Some(group.id()));
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_name_that_is_empty_or_holds_a_slash_is_refused() {
        let node = node(NodeConfig::default()).await;
        for name in ["", "live/studio", "cam/"] {
            let err = node
                .publish(name)
                .build::<broadcast::Producer>()
                .expect_err(name);
            assert!(matches!(err, Error::InvalidName { .. }), "{name}: {err:#}");
            assert!(err.to_string().contains("publish_at"), "{err}");
            assert!(node.ticket_for(node.id(), name).is_err(), "{name}");
        }
        node.shutdown().await;
    }

    /// The body is built before the announcement, so a reader that subscribes at once finds it.
    #[tokio::test]
    async fn the_body_exists_before_the_broadcast_is_announced() {
        let node = node(NodeConfig::default()).await;
        let mut announced = node.route_table().announced();
        let publication = node
            .publish("catalog")
            .build_with(|producer| {
                producer
                    .create_track("catalog", None)
                    .ok_or("the track exists")
            })
            .expect("publish");
        crate::test_util::announced(&mut announced, publication.path().as_str()).await;
        let subscription = node
            .subscribe(publication.path())
            .from(node.id())
            .await
            .expect("our own publication");
        subscription
            .broadcast()
            .track("catalog")
            .expect("the catalog is there at once");
        node.shutdown().await;
    }

    #[tokio::test]
    async fn dropping_the_last_handle_unpublishes_and_frees_the_path() {
        let node = node(NodeConfig::default()).await;
        let first: Publication = node.publish("cam").build().expect("publish");
        let weak = first.downgrade();
        let kept = first.clone();
        drop(first);
        assert!(!weak.is_withdrawn(), "a clone keeps it published");
        let err = node
            .publish("cam")
            .build::<broadcast::Producer>()
            .expect_err("the clone holds the path");
        assert!(matches!(err, Error::AlreadyPublished { .. }), "{err:#}");

        drop(kept);
        assert!(weak.is_withdrawn(), "the last handle unpublished");
        let _again: Publication = node.publish("cam").build().expect("the path is free");
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_body_that_outlives_the_handles_stays_open_and_unannounced() {
        let node = node(NodeConfig::default()).await;
        let cam: Publication = node.publish("cam").build().expect("publish");
        let path = cam.path().clone();
        let body = cam.broadcast().clone();
        drop(cam);
        assert!(!body.consume().is_closed(), "the body is still open");
        assert_eq!(audience_at(&node, &path), None, "and no longer published");
        node.shutdown().await;
    }

    #[tokio::test]
    async fn publications_follow_publish_and_unpublish() {
        let node = node(NodeConfig::default()).await;
        let mut publications = node.published_paths();
        assert!(publications.get().is_empty());
        let cam: Publication = node.publish("cam").build().expect("publish");
        assert_eq!(publications.get(), BTreeSet::from([cam.path().clone()]));
        let path = cam.path().clone();
        drop(cam);
        assert!(!publications.get().contains(&path));
        node.shutdown().await;
    }

    /// A peers task that `set_audience` replaced cannot write its old set back.
    ///
    /// Aborting the task does not stop one that already waits on the lock, so
    /// this calls the step it takes under the lock with its old generation.
    #[tokio::test]
    async fn a_replaced_peers_task_does_not_restore_its_set() {
        let node = node(NodeConfig::default()).await;
        let (revoked, kept) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let old = BTreeSet::from([revoked, kept]);
        let publication: Publication = node
            .publish("cam")
            .audience(Audience::peers(old.clone()))
            .build()
            .expect("publish");
        let new = BTreeSet::from([kept]);
        publication
            .set_audience(Audience::peers(new.clone()))
            .expect("outside any peer group");

        let id = publication.inner.core.id;
        {
            let mut state = node.shared.state.lock().expect("poisoned");
            assert!(!apply_peers(&mut state, id, 0, old), "the old task wrote");
            assert_eq!(
                state.publications[&id].audience,
                ResolvedAudience::Peers(new)
            );
        }
        node.shutdown().await;
    }
}
