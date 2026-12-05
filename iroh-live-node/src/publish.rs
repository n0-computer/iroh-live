//! Publications: a broadcast created at a path in the route table, for an audience.
//!
//! [`Node::publish`](crate::Node::publish) and
//! [`Node::publish_at`](crate::Node::publish_at) return a [`PublishBuilder`],
//! whose terminals build the body and announce the broadcast. The
//! [`Publication`] they return owns the publication: the last clone to drop
//! unpublishes it.

use std::{
    collections::BTreeSet,
    fmt,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use iroh::EndpointId;
use moq_ext_json::ValueWriter;
use moq_net::{
    Path, Prefix, broadcast,
    origin::{self, RouteOptions},
    track,
};
use n0_error::{AnyError, e};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watcher;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, debug_span, info};

use crate::{
    BroadcastTicket, Error, Node, PathConvention, json,
    node::Shared,
    peer_group::{PeerGroup, is_hint_path},
    state::{PublicationEntry, State},
};

/// Who may see a publication.
///
/// See [`moq_ext_access::Audience`].
pub type Audience = moq_ext_access::Audience<EndpointId>;

/// An [`Audience`] as the registry keeps it: the current set, not its watcher.
pub(crate) type AudienceKind = moq_ext_access::AudienceKind<EndpointId>;

/// A publication that ends this soon after it starts most likely lost its handle by mistake.
const DROPPED_AT_ONCE: Duration = Duration::from_millis(50);

/// Sets up one publication. Built by [`Node::publish`] and [`Node::publish_at`].
///
/// The defaults: the node's convention places the name, and every session
/// whose grant covers the path sees the broadcast, attached media relays
/// included. A terminal builds the body, announces the broadcast and
/// returns the [`Publication`].
///
/// # Examples
///
/// ```no_run
/// # fn run(node: iroh_live_node::Node, viewer: iroh::EndpointId)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use iroh_live_node::{LivePaths, Publication, moq_net::broadcast};
///
/// // live/<this node's id>/preview, to one peer only.
/// let preview: Publication<broadcast::Producer> =
///     node.publish("preview").to_peers([viewer]).build()?;
/// // studio/a/<this node's id>/monitor.
/// let monitor: Publication = node
///     .publish("monitor")
///     .paths(LivePaths::with_root("studio/a".parse()?))
///     .build()?;
/// // Exactly this path, such as a space a token grants.
/// let shared: Publication = node.publish_at("spaces/alice/bob/cam").build()?;
/// # drop((preview, monitor, shared));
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
}

/// Where a [`PublishBuilder`] puts its broadcast.
#[derive(Debug)]
enum Place {
    /// A name, placed by `paths`, or by the node's convention if `None`.
    Named {
        name: String,
        paths: Option<Arc<dyn PathConvention>>,
    },
    /// Exactly this path, or the error that parsing it gave.
    At(Result<Path, Error>),
}

impl<'a> PublishBuilder<'a> {
    /// Returns a builder that places `name` with the node's convention.
    pub(crate) fn named(node: &'a Node, name: &str) -> Self {
        Self {
            node,
            place: Place::Named {
                name: name.to_owned(),
                paths: None,
            },
            audience: Audience::Granted,
        }
    }

    /// Returns a builder that publishes at exactly `path`.
    pub(crate) fn at(node: &'a Node, path: Result<Path, Error>) -> Self {
        Self {
            node,
            place: Place::At(path),
            audience: Audience::Granted,
        }
    }

    /// Puts the name where `paths` says, such as a convention of your own.
    ///
    /// `.paths(LivePaths::with_root(root))` puts it at
    /// `<root>/<this node's id>/<name>`.
    ///
    /// Does nothing on a [`publish_at`](Node::publish_at) builder, whose path
    /// is fixed, and a debug build asserts that it is not called there.
    pub fn paths(mut self, paths: impl PathConvention) -> Self {
        match &mut self.place {
            Place::Named { paths: place, .. } => *place = Some(Arc::new(paths)),
            Place::At(_) => debug_assert!(false, "a publish_at builder takes no convention"),
        }
        self
    }

    /// Shows the broadcast only to `peers`.
    ///
    /// Never offered to a media relay, which would forward it to anyone. Do
    /// not put a relay's endpoint id in the set, see [`Audience::Peers`].
    pub fn to_peers(self, peers: impl IntoIterator<Item = EndpointId>) -> Self {
        self.audience(Audience::peers(peers))
    }

    /// Publishes into a peer group, at `<root>/<this node's id>/<name>` and to its members only.
    ///
    /// The audience follows the peer group's member list. On a
    /// [`publish_at`](Node::publish_at) builder only the audience changes, and
    /// the path has to lie under the peer group's root.
    pub fn to_peer_group(mut self, peer_group: &PeerGroup) -> Self {
        if let Place::Named { paths, .. } = &mut self.place {
            *paths = Some(Arc::new(peer_group.paths().clone()));
        }
        self.audience(peer_group.audience())
    }

    /// Shows the broadcast to `audience`, such as a set the caller keeps changing.
    pub fn audience(mut self, audience: Audience) -> Self {
        self.audience = audience;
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
    /// `/`, [`Error::Duplicate`] if another publication has the path,
    /// [`Error::InvalidPath`] or [`Error::Moq`] for a path that cannot be
    /// published, [`Error::Fill`] if `B` cannot be built, and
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
    /// `fill` runs once, and what it returns becomes the publication's body.
    /// Create the tracks a reader needs first there, such as a catalog. It
    /// runs before the node takes its lock, so it may call back into the
    /// node. If the path turns out to be taken, the broadcast is closed and
    /// the body is dropped.
    ///
    /// # Errors
    ///
    /// As [`build`](Self::build). `fill` may fail with any error that boxes
    /// into a `std::error::Error`, an `anyhow::Error` included, which closes
    /// the broadcast.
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
            Place::Named { name, paths } => {
                check_name(&name)?;
                match paths {
                    Some(paths) => paths.path_for(node.id(), &name)?,
                    None => node.shared.paths.path_for(node.id(), &name)?,
                }
            }
        };
        node.warn_if_unreachable(&path);
        publish_owned(
            &node.shared,
            path,
            self.audience,
            Publisher::Application,
            fill,
        )
    }

    /// Publishes a broadcast whose one track `track` holds a latest value.
    ///
    /// For state such as a setting, a status or a result: each
    /// [`update`](ValueWriter::update) replaces the value, and a reader that
    /// subscribes late gets the current one at once. The track counts
    /// milliseconds, and the [`ValueWriter`] stamps each update with the time
    /// it is made. The track exists before the broadcast is announced, so no
    /// reader misses it. Readers open it with
    /// [`Subscription::value_track`](crate::Subscription::value_track). To put
    /// the track next to others, create it in
    /// [`build_with`](Self::build_with) and pass it to [`ValueWriter::new`].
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
    /// let latency = node.publish("control").build_value::<u64>("latency")?;
    /// latency.broadcast().update(&150)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn build_value<T: Serialize>(
        self,
        track: &str,
    ) -> Result<Publication<ValueWriter<T>>, Error> {
        self.build_with(|broadcast| {
            let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
            let track = broadcast
                .create_track(track, info)
                .ok_or(moq_net::Error::Duplicate)?;
            Ok::<_, moq_net::Error>(ValueWriter::new(track, json::snapshot::Config::default()))
        })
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

/// A published broadcast, and what it was built into.
///
/// The broadcast stays published while any clone of this handle lives. The
/// last clone to drop unpublishes it, so bind the handle to a name: `let _ =
/// node.publish("cam").build::<B>()?` unpublishes at once. It also ends
/// with [`unpublish`](Self::unpublish), when its broadcast closes, and when
/// the node shuts down.
///
/// The broadcast lives in the node's route table: every link whose peer may
/// see it serves that one broadcast, with no copy in between. Fill it
/// through [`broadcast`](Self::broadcast). Cheap to clone.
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
/// // Narrow it to one peer, who then holds the only route to it.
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
        let lived = self.core.published_at.elapsed();
        if lived < DROPPED_AT_ONCE {
            debug!(
                path = %self.core.path,
                ?lived,
                "the last handle dropped right after publishing; bind it to a name, \
                 since `let _ =` drops it at once"
            );
        } else {
            debug!(path = %self.core.path, "the last handle dropped");
        }
        self.core.unpublish();
    }
}

/// The parts of a publication that do not keep it published.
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

impl<B> PartialEq for Publication<B> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner.core, &other.inner.core)
    }
}

impl<B> Eq for Publication<B> {}

impl<B> Publication<B> {
    /// Returns the path the broadcast is published at.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.core.path
    }

    /// Returns the ticket that names this publication.
    ///
    /// It holds the node's endpoint id and the path. Add a relay and a token
    /// with [`BroadcastTicket::with_relay`] and [`BroadcastTicket::with_token`].
    #[must_use]
    pub fn ticket(&self) -> BroadcastTicket {
        self.inner.core.ticket()
    }

    /// Returns what the broadcast was built into.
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
    /// [`moq_net::Error::Unauthorized`]. Does nothing once withdrawn.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotPeerGroupAudience`] when the path and the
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
        let audience = state.audience_kind(&audience);
        state.set_audience(core.id, audience);
        Ok(())
    }

    /// Withdraws the publication from every link and from the route table.
    ///
    /// Peers lose the path, and what they read there ends with
    /// [`moq_net::Error::Unauthorized`]. The broadcast stays open for whoever
    /// holds it, unannounced.
    pub fn unpublish(&self) {
        self.inner.core.unpublish();
    }

    /// Returns a reference that does not keep the publication published.
    ///
    /// For a service that follows a publication it does not own, such as a
    /// task that ends with it.
    pub fn downgrade(&self) -> WeakPublication {
        WeakPublication {
            core: self.inner.core.clone(),
        }
    }
}

/// A reference to a [`Publication`] that does not keep it published.
///
/// Returned by [`Publication::downgrade`]. The publication ends when its
/// last [`Publication`] handle drops, whatever weak references remain.
#[derive(Debug, Clone)]
pub struct WeakPublication {
    core: Arc<Core>,
}

impl PartialEq for WeakPublication {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.core, &other.core)
    }
}

impl Eq for WeakPublication {}

impl WeakPublication {
    /// Returns the path the broadcast is published at.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.core.path
    }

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

    /// Withdraws the publication, as [`Publication::unpublish`] does.
    pub fn unpublish(&self) {
        self.core.unpublish();
    }
}

/// Returns a task that re-authorizes the node's links as a `Peers` set changes.
///
/// `None` for any other audience. A `PeerGroup` audience follows the member
/// list in the node's registry, which needs no task. Holds the node weakly,
/// since the task lives in the state it updates. `generation` is the publication's audience
/// generation the task was started for.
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
    state.set_audience(id, AudienceKind::Peers(peers));
    true
}

/// Who publishes: the application, or a peer group of this node for itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Publisher {
    /// The application, which keeps to the peer groups' rules.
    Application,
    /// A peer group, which publishes its member's hint in its reserved subtree.
    PeerGroup,
}

/// Publishes a broadcast at `path`, for the [`PublishBuilder`] terminals.
///
/// Creates the broadcast and runs `fill` before taking the node's lock, so a
/// fill that panics or calls back into the node cannot poison or deadlock
/// it. The broadcast stays unannounced until, under the lock, every link
/// is authorized for it.
fn publish<T, E>(
    shared: &Arc<Shared>,
    path: Path,
    audience: Audience,
    publisher: Publisher,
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
    if publisher == Publisher::Application
        && let Err(err) = check_peer_group_audience(&state, &path, &audience)
    {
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

/// Publishes at `path` for `audience`, into an owning [`Publication`].
///
/// As [`PublishBuilder::build_with`], for the node's own tasks, which hold
/// the shared state but no [`Node`].
pub(crate) fn publish_owned<T, E>(
    shared: &Arc<Shared>,
    path: Path,
    audience: Audience,
    publisher: Publisher,
    fill: impl FnOnce(&broadcast::Producer) -> Result<T, E>,
) -> Result<Publication<T>, Error>
where
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (core, body) = publish(shared, path, audience, publisher, fill)?;
    Ok(Publication {
        inner: Arc::new(Owned { core, body }),
    })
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
            return Err(e!(Error::Duplicate { path: path.clone() }));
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

/// Refuses a publication whose path and peer group audience do not match.
///
/// A path under a peer group's root needs the peer group's audience, and a
/// peer group's audience needs a path under the root of a peer group that
/// exists. The hint subtree, `<root>/.hint`, is refused whatever the
/// audience.
fn check_peer_group_audience(state: &State, path: &Path, audience: &Audience) -> Result<(), Error> {
    let under = state
        .peer_groups
        .iter()
        .find(|(_, peer_group)| path.has_prefix(&peer_group.root));
    let fits = match (under, audience) {
        (None, Audience::PeerGroup(_)) => false,
        (None, _) => true,
        (Some((_, peer_group)), _) if is_hint_path(&peer_group.root, path) => {
            return Err(e!(Error::ReservedPath {
                path: path.clone(),
                reason: "a peer group's hints live under <root>/.hint"
            }));
        }
        (Some((id, _)), audience) => {
            matches!(audience, Audience::PeerGroup(audience) if audience == id)
        }
    };
    match fits {
        true => Ok(()),
        false => Err(e!(Error::NotPeerGroupAudience {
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
    use moq_ext_access::PathOwnership;
    use moq_net::Prefixes;
    use n0_watcher::Watcher;

    use super::*;
    use crate::{LivePaths, NodeConfig, Reach};

    /// Puts a peer's broadcasts at `stage/<peer>/<name>`.
    #[derive(Debug, Clone)]
    struct StagePaths;

    impl PathConvention for StagePaths {
        fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, Error> {
            Ok(format!("stage/{publisher}/{name}").try_into()?)
        }
    }

    impl PathOwnership<EndpointId> for StagePaths {
        fn domain(&self) -> Prefixes {
            Prefixes::from("stage".parse::<Prefix>().expect("a prefix"))
        }

        fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
            Prefixes::from(format!("stage/{peer}").parse::<Prefix>().expect("a prefix"))
        }

        fn owner_of(&self, path: &str) -> Option<EndpointId> {
            let (peer, _name) = path.strip_prefix("stage/")?.split_once('/')?;
            peer.parse().ok()
        }
    }

    async fn node(config: NodeConfig) -> Node {
        Node::new(crate::test_util::endpoint().await, config)
    }

    /// Returns the audience the registry keeps for the publication at `path`.
    fn audience_at(node: &Node, path: &Path) -> Option<AudienceKind> {
        let state = node.shared.state.lock().expect("poisoned");
        let id = state.publication_at(path)?;
        Some(state.publications[&id].audience.clone())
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
        assert_eq!(audience_at(&node, cam.path()), Some(AudienceKind::Granted));
        assert_eq!(cam.ticket().peer(), node.id());
        assert_eq!(cam.ticket().path(), cam.path());
        assert_eq!(
            node.ticket_for(node.id(), "cam").expect("a ticket"),
            cam.ticket()
        );
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_node_convention_moves_publish_and_ticket_for() {
        let node = node(NodeConfig::default().with_paths(StagePaths)).await;
        let cam: Publication = node.publish("cam").build().expect("publish");
        assert_eq!(cam.path().as_str(), format!("stage/{}/cam", node.id()));
        let peer = SecretKey::generate().public();
        let ticket = node.ticket_for(peer, "cam").expect("a ticket");
        assert_eq!(ticket.path().as_str(), format!("stage/{peer}/cam"));
        node.shutdown().await;
    }

    #[tokio::test]
    async fn paths_and_publish_at_place_as_documented() {
        let node = node(NodeConfig::default()).await;
        let id = node.id();
        let under: Publication = node
            .publish("monitor")
            .paths(LivePaths::with_root("studio/a".parse().expect("a prefix")))
            .build()
            .expect("publish");
        assert_eq!(under.path().as_str(), format!("studio/a/{id}/monitor"));
        let staged: Publication = node
            .publish("cam")
            .paths(StagePaths)
            .build()
            .expect("publish");
        assert_eq!(staged.path().as_str(), format!("stage/{id}/cam"));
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
            Some(AudienceKind::Peers(BTreeSet::from([viewer])))
        );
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

    #[tokio::test]
    async fn a_failed_fill_closes_the_broadcast_and_frees_the_path() {
        let node = node(NodeConfig::default()).await;
        let mut seen = None;
        let err = node
            .publish("failed")
            .build_with(|producer| {
                seen = Some(producer.consume());
                Err::<(), _>("no tracks")
            })
            .expect_err("the fill fails");
        assert!(matches!(err, Error::Fill { .. }), "{err:#}");
        assert!(seen.expect("the fill ran").is_closed());
        let _again: Publication = node.publish("failed").build().expect("the path is free");
        node.shutdown().await;
    }

    /// The body is built before the announcement, so a reader that subscribes at once finds it.
    #[tokio::test]
    async fn the_body_exists_before_the_broadcast_is_announced() {
        let node = node(NodeConfig::default()).await;
        let mut announced = node.origin().announced();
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
            .subscribe(publication.path(), Reach::Direct(node.id()))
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
        assert!(matches!(err, Error::Duplicate { .. }), "{err:#}");

        drop(kept);
        assert!(weak.is_withdrawn(), "the last handle unpublished");
        let _again: Publication = node.publish("cam").build().expect("the path is free");
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_weak_publication_keeps_nothing_and_unpublishes() {
        let node = node(NodeConfig::default()).await;
        let cam: Publication = node.publish("cam").build().expect("publish");
        let weak = cam.downgrade();
        assert_eq!(weak.path(), cam.path());
        weak.unpublish();
        assert!(cam.is_withdrawn());
        n0_future::time::timeout(Duration::from_secs(1), cam.withdrawn())
            .await
            .expect("withdrawn resolves");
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
        let mut publications = node.publications();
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
            assert_eq!(state.publications[&id].audience, AudienceKind::Peers(new));
        }
        node.shutdown().await;
    }
}
