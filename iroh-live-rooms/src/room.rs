//! The room handle, and the path convention of room broadcasts.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, Weak},
    time::Instant,
};

use iroh::EndpointId;
use iroh_gossip::TopicId;
use iroh_live_node::{Audience, Node, PathOwnership, Publication, Subscription, ValueWriter};
use moq_net::{Prefix, Prefixes, broadcast, track};
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::{Watchable, Watcher};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info};

use crate::{rooms::Error, ticket::RoomTicket};

/// Who is in a room, and what each member publishes into it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomState {
    /// Every other member, by endpoint id. This node is not among them.
    pub members: BTreeMap<EndpointId, RoomMember>,
}

impl RoomState {
    /// Returns the name member `id` goes by: its display name, or its short endpoint id.
    ///
    /// The short id stands in for a member that announced no name, and for an
    /// id that is not a member, such as one that just left.
    #[must_use]
    pub fn member_name(&self, id: EndpointId) -> String {
        self.members
            .get(&id)
            .and_then(|member| member.display_name.clone())
            .unwrap_or_else(|| id.fmt_short().to_string())
    }
}

/// One member of a room.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomMember {
    /// The name the member announced, if any.
    pub display_name: Option<String>,
    /// The broadcasts the member publishes into the room, by name.
    pub broadcasts: BTreeSet<String>,
    /// Whether this node has a direct session with the member.
    pub connection: MemberConnection,
}

impl RoomMember {
    /// Returns whether the member counts as here: its last direct session with this node has not closed.
    ///
    /// The room lists a member until it leaves or its lease runs out, which
    /// for a member that vanished takes minutes. One whose last direct
    /// session closed is most likely gone already, as
    /// [`MemberConnection::Disconnected`] describes, so this counts it out
    /// sooner. A member without a direct session yet counts as here.
    #[must_use]
    pub fn is_present(&self) -> bool {
        !matches!(self.connection, MemberConnection::Disconnected { .. })
    }
}

/// Whether this node has a direct session with a room member.
///
/// Gossip lists a member until its lease runs out, about two minutes after
/// its last renewal. A member that vanishes without [`Room::leave`] stays
/// listed for that long. This node's sessions tell sooner: a member turns
/// [`Disconnected`](Self::Disconnected) once its last direct session closes.
///
/// Only direct sessions count, dialed or accepted, as [`Node::sessions`]
/// lists them. The room's gossip connections do not count, and neither does
/// a route through a media relay. A member that had no direct session with this
/// node while listed is [`Unknown`](Self::Unknown). It may be present or
/// gone, and only its lease tells which.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MemberConnection {
    /// This node has not had a direct session with the member since it was listed.
    #[default]
    Unknown,
    /// This node has a direct session with the member open.
    Connected,
    /// The last direct session with the member closed, and none is open.
    ///
    /// A close from either side counts, including one that this node asked
    /// for with [`Session::close`](iroh_live_node::Session::close). A member
    /// whose process exits closes its sessions at once. A member that crashes
    /// or loses its network closes nothing, so this node notices only when
    /// the QUIC idle timeout ends the session, after 30 seconds by default.
    /// A new session makes the member [`Connected`](Self::Connected) again.
    Disconnected {
        /// When this node saw the last session close.
        since: Instant,
    },
}

/// A joined room.
///
/// Cheap to clone. [`leave`](Self::leave) leaves the room for every clone.
/// Dropping the last clone leaves it too, in the background: the other
/// members are told and this member's publications are withdrawn, within
/// seconds even if every other member is gone.
/// [`Rooms::leave_all`](crate::Rooms::leave_all) waits for such leaves, and
/// dropping the last [`Rooms`](crate::Rooms) clone cuts them short.
#[derive(Debug, Clone)]
pub struct Room {
    pub(crate) inner: Arc<Inner>,
    pub(crate) _joined: Arc<Joined>,
}

/// Keeps a room joined while any [`Room`] handle holds it.
///
/// Dropping it tells the room's actor to leave.
#[derive(Debug)]
pub(crate) struct Joined {
    /// Never sent on: the actor's receiver resolves once it drops.
    pub(crate) _dropped: oneshot::Sender<()>,
}

/// A room that does not keep it joined, see [`Room::downgrade`].
#[derive(Debug)]
pub(crate) struct WeakRoom {
    inner: Weak<Inner>,
    joined: Weak<Joined>,
}

impl WeakRoom {
    /// Returns the room if a handle still keeps it joined.
    pub(crate) fn upgrade(&self) -> Option<Room> {
        Some(Room {
            inner: self.inner.upgrade()?,
            _joined: self.joined.upgrade()?,
        })
    }

    /// Returns whether every handle dropped, so the room leaves or has left.
    pub(crate) fn is_dropped(&self) -> bool {
        self.joined.strong_count() == 0
    }

    /// Returns the room's shared state while its actor runs, including while it leaves.
    pub(crate) fn inner(&self) -> Option<Arc<Inner>> {
        self.inner.upgrade()
    }
}

/// What every handle of a room shares with its actor.
#[derive(derive_more::Debug)]
pub(crate) struct Inner {
    /// This node's endpoint id.
    pub(crate) me: EndpointId,
    pub(crate) ticket: RoomTicket,
    #[debug(skip)]
    pub(crate) node: Node,
    pub(crate) state: Watchable<RoomState>,
    /// The members' ids, which every publication into the room is offered to.
    pub(crate) members: Watchable<BTreeSet<EndpointId>>,
    /// Asks the actor to leave, and hears back once it did.
    #[debug(skip)]
    pub(crate) leave: mpsc::Sender<oneshot::Sender<()>>,
    /// This member's publications, by name.
    #[debug(skip)]
    pub(crate) local: Mutex<BTreeMap<String, LocalPublication>>,
    /// Bumped whenever [`Inner::local`] changes, so the actor re-announces.
    pub(crate) local_changed: Watchable<u64>,
    /// The name this member announces.
    pub(crate) display_name: Watchable<Option<String>>,
    /// Set once the actor has stopped.
    pub(crate) done: Watchable<bool>,
    /// Asks the actor to resubscribe to its gossip map, and hears back once it did.
    #[cfg(feature = "test-util")]
    #[debug(skip)]
    pub(crate) restart_map: mpsc::Sender<oneshot::Sender<()>>,
}

/// One of this member's publications.
pub(crate) struct LocalPublication {
    pub(crate) publication: Publication,
    /// Forgets the entry once the publication is withdrawn, however it goes.
    _withdrawn: AbortOnDropHandle<()>,
}

impl Room {
    /// Ends the room's gossip map subscription, as smol-kv does with one that falls behind.
    ///
    /// Returns once the room has resubscribed. Only for tests of that path,
    /// which no test can reach otherwise.
    #[cfg(feature = "test-util")]
    #[doc(hidden)]
    pub async fn restart_map_subscription(&self) {
        let (reply, resubscribed) = oneshot::channel();
        if self.inner.restart_map.send(reply).await.is_ok() {
            resubscribed.await.ok();
        }
    }

    /// Returns a ticket for this room with this member as its bootstrap peer.
    #[must_use]
    pub fn ticket(&self) -> RoomTicket {
        self.inner.ticket.with_bootstrap(self.inner.me)
    }

    /// Returns the members, their broadcasts and connections, as they change.
    #[must_use]
    pub fn state(&self) -> n0_watcher::Direct<RoomState> {
        self.inner.state.watch()
    }

    /// Publishes a broadcast into the room as `name`, to its members only, and returns it.
    ///
    /// The path is `rooms/<this member>/<topic>/<name>`. `B` is built from the
    /// route table's `broadcast::Producer`: a `LocalBroadcast`, or the producer
    /// itself. The broadcast stays announced until it closes,
    /// [`unpublish`](Self::unpublish) takes it out, or the room is left.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidName`] for an empty name or one holding a
    /// slash, [`Error::Node`] if the name is already published or `B`
    /// cannot be built, and [`Error::Left`] once the room was left.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn publish<B>(&self, name: &str) -> Result<B, Error>
    where
        B: TryFrom<broadcast::Producer, Error: std::error::Error + Send + Sync + 'static>,
    {
        let path = self.local_path(name)?;
        // `B` is built before the broadcast is announced, so no member finds
        // it without the tracks `B` creates, such as a catalog.
        let mut filled = None;
        let publication: Publication = self
            .inner
            .node
            .publish_at(path)
            .audience(self.audience())
            .build_with(|producer| {
            filled = Some(B::try_from(producer.clone())?);
            Ok::<_, B::Error>(producer.clone())
        })?;
        self.add_local(name, &publication, None);
        Ok(filled.expect("the fill ran"))
    }

    /// Publishes a broadcast into the room as `name` whose one track `track` holds a latest-value JSON value.
    ///
    /// For state the members share, such as presence, a cursor or a game:
    /// each [`update`](ValueWriter::update) replaces the value, and a member
    /// that subscribes late gets the current one at once. Members read it
    /// from everyone with [`read_values`](Self::read_values), or from one
    /// member with [`subscribe`](Self::subscribe) and
    /// [`Subscription::value_track`]. The track exists before the broadcast
    /// is announced, so no member misses it, and the broadcast carries no
    /// media catalog. The last clone of the writer to drop finishes the track
    /// and closes the broadcast, which takes `name` out of the room. Otherwise
    /// it stays as [`publish`](Self::publish) describes.
    ///
    /// # Errors
    ///
    /// As [`publish`](Self::publish).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(room: iroh_live_rooms::Room) -> Result<(), Box<dyn std::error::Error>> {
    /// let presence = room.publish_value::<String>("presence", "status")?;
    /// presence.update(&"typing".to_owned())?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn publish_value<T: Serialize>(
        &self,
        name: &str,
        track: &str,
    ) -> Result<ValueWriter<T>, Error> {
        let path = self.local_path(name)?;
        let mut writer = None;
        let publication: Publication = self
            .inner
            .node
            .publish_at(path)
            .audience(self.audience())
            .build_with(|producer| {
            let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
            let track = producer
                .create_track(track, info)
                .ok_or(moq_net::Error::Duplicate)?;
            writer = Some(ValueWriter::new(
                track,
                moq_json::snapshot::Config::default(),
            ));
            Ok::<_, moq_net::Error>(producer.clone())
        })?;
        let writer = writer.expect("the fill ran");
        self.add_local(name, &publication, Some(writer.producer().demand()));
        Ok(writer)
    }

    /// Returns the path of this member's broadcast `name` in the room.
    ///
    /// Fails as [`publish`](Self::publish) does for an invalid name or a left room.
    fn local_path(&self, name: &str) -> Result<String, Error> {
        if name.is_empty() || name.contains('/') {
            return Err(e!(Error::InvalidName {
                name: name.to_owned()
            }));
        }
        if self.inner.done.get() {
            return Err(e!(Error::Left));
        }
        Ok(room_path(self.inner.ticket.topic_id(), self.inner.me, name))
    }

    /// Returns the audience of this member's room broadcasts, the other members.
    fn audience(&self) -> Audience {
        Audience::Peers(self.inner.members.clone())
    }

    /// Announces `publication` as this member's broadcast `name`, until it is withdrawn.
    ///
    /// With `track`, closes the broadcast once that track ends, which
    /// withdraws it.
    fn add_local(&self, name: &str, publication: &Publication, track: Option<track::Demand>) {
        info!(%name, path = %publication.path(), "published into the room");
        {
            let mut local = self.inner.local.lock().expect("poisoned");
            // Spawned under the lock, so the task cannot run before the entry
            // exists.
            let withdrawn = {
                let inner = Arc::downgrade(&self.inner);
                let name = name.to_owned();
                let publication = publication.clone();
                AbortOnDropHandle::new(tokio::spawn(async move {
                    let ended = async {
                        match track {
                            // Ends with any outcome, a finish or a drop.
                            Some(track) => drop(track.closed().await),
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        () = publication.withdrawn() => {}
                        () = ended => {
                            debug!(%name, "the value track ended, closing the broadcast");
                            publication.broadcast().close();
                            publication.withdrawn().await;
                        }
                    }
                    if let Some(inner) = inner.upgrade() {
                        debug!(%name, "room broadcast withdrawn");
                        inner.remove_local(&name, &publication);
                    }
                }))
            };
            local.insert(
                name.to_owned(),
                LocalPublication {
                    publication: publication.clone(),
                    _withdrawn: withdrawn,
                },
            );
        }
        self.inner.bump_local();
    }

    /// Takes `name` out of the room, if this member publishes it.
    ///
    /// The broadcast stays open for whoever holds it, unannounced. Returns
    /// whether `name` was published.
    #[must_use]
    pub fn unpublish(&self, name: &str) -> bool {
        let publication = self
            .inner
            .local
            .lock()
            .expect("poisoned")
            .get(name)
            .map(|local| local.publication.clone());
        match publication {
            Some(publication) => {
                // Its withdrawn task takes the name out of the announcement.
                publication.unpublish();
                true
            }
            None => false,
        }
    }

    /// Resolves `peer`'s broadcast `name` over the session with that member.
    ///
    /// Reads what the member itself announces on that session, so no other
    /// peer can stand in for it. Waits until the member announces `name`, so
    /// bound the wait if the member may never publish it.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Left`] once the room was left, and with
    /// [`Error::Node`] if the member cannot be dialed, the node's policy does
    /// not grant the member its [`RoomPaths`] scope, or the session ends
    /// before the member announces `name`.
    pub async fn subscribe(&self, peer: EndpointId, name: &str) -> Result<Subscription, Error> {
        if self.inner.done.get() {
            return Err(e!(Error::Left));
        }
        let path = room_path(self.inner.ticket.topic_id(), peer, name);
        let session = self.inner.node.connect(peer).await?;
        Ok(session.subscribe(path).await?)
    }

    /// Sets the name other members see, or clears it.
    pub fn set_display_name(&self, name: Option<String>) {
        self.inner.display_name.set(name).ok();
    }

    /// Leaves the room for every clone of this handle.
    ///
    /// Tells the other members and withdraws this member's publications.
    /// Subscriptions made with [`subscribe`](Self::subscribe) stay open, so
    /// drop them too. Returns within seconds even if every other member is
    /// gone. Idempotent. Not cancellation safe: call it again to finish.
    pub async fn leave(&self) {
        self.inner.leave().await;
    }

    /// Returns a handle that does not keep the room joined.
    pub(crate) fn downgrade(&self) -> WeakRoom {
        WeakRoom {
            inner: Arc::downgrade(&self.inner),
            joined: Arc::downgrade(&self._joined),
        }
    }
}

impl Drop for Inner {
    /// Unpublishes this member's broadcasts that are still listed.
    ///
    /// The actor withdraws them as it stops. This covers an actor that did
    /// not get there, such as one that panicked, so that rejoining can
    /// publish the same names.
    fn drop(&mut self) {
        for local in self.local.get_mut().expect("poisoned").values() {
            local.publication.unpublish();
        }
    }
}

impl Inner {
    /// Asks the actor to leave, and waits until it stopped.
    ///
    /// Also waits for a leave in progress, such as one the last handle's drop
    /// started: the actor reads no more requests then, and the request ends
    /// with it.
    pub(crate) async fn leave(&self) {
        let (reply, reply_rx) = oneshot::channel();
        if self.leave.send(reply).await.is_ok() {
            reply_rx.await.ok();
        }
        let mut done = self.done.watch();
        while !done.get() {
            if done.updated().await.is_err() {
                break;
            }
        }
    }

    /// Forgets the local publication `name`, if it is still `publication`.
    ///
    /// Compared by identity: `name` may have been published anew since, and
    /// the new publication must stay.
    pub(crate) fn remove_local(&self, name: &str, publication: &Publication) {
        let mut local = self.local.lock().expect("poisoned");
        if local
            .get(name)
            .is_some_and(|entry| entry.publication == *publication)
        {
            local.remove(name);
            drop(local);
            self.bump_local();
        }
    }

    /// Signals the actor that [`Inner::local`] changed.
    pub(crate) fn bump_local(&self) {
        self.local_changed.set(self.local_changed.get() + 1).ok();
    }

    /// Returns the names this member publishes into the room.
    pub(crate) fn local_names(&self) -> BTreeSet<String> {
        self.local
            .lock()
            .expect("poisoned")
            .keys()
            .cloned()
            .collect()
    }
}

/// The paths of room broadcasts, `rooms/<member>/<topic>/<name>`.
///
/// A member owns the prefix `rooms/<member>`, which names it before the
/// topic so that one prefix covers every room it is in. A node that runs
/// rooms lets every peer publish there, with
/// `NodeConfig::default().with_path_ownership(RoomPaths::all()).with_publish_own_paths()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomPaths {
    /// The one room these paths are of, or `None` for every room.
    topic: Option<TopicId>,
}

impl RoomPaths {
    /// The first segment of every room path.
    pub const ROOT: &str = "rooms";

    /// Returns the ownership rule over every room.
    #[must_use]
    pub fn all() -> Self {
        Self { topic: None }
    }
}

impl PathOwnership<EndpointId> for RoomPaths {
    fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
        Prefixes::from(publish_scope(*peer))
    }

    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        let (topic, member, _name) = parse_room_path(path)?;
        self.topic.is_none_or(|own| own == topic).then_some(member)
    }
}

/// Returns the prefix `member` publishes room broadcasts under, `rooms/<member>`.
fn publish_scope(member: EndpointId) -> Prefix {
    format!("{}/{member}", RoomPaths::ROOT)
        .parse()
        .expect("an endpoint id is a valid path segment")
}

/// Returns the path a room broadcast lives at: `rooms/<publisher>/<topic>/<name>`.
pub(crate) fn room_path(topic: TopicId, publisher: EndpointId, name: &str) -> String {
    format!("{}/{publisher}/{topic}/{name}", RoomPaths::ROOT)
}

/// Returns the topic, publisher and name of a room broadcast's path.
///
/// Returns `None` for any other path, and for a topic or publisher that is
/// not spelled canonically.
fn parse_room_path(path: &str) -> Option<(TopicId, EndpointId, &str)> {
    let (publisher_str, rest) = path
        .strip_prefix(RoomPaths::ROOT)?
        .strip_prefix('/')?
        .split_once('/')?;
    let (topic_str, name) = rest.split_once('/')?;
    let topic: TopicId = topic_str.parse().ok()?;
    let publisher: EndpointId = publisher_str.parse().ok()?;
    let canonical = topic.to_string() == topic_str && publisher.to_string() == publisher_str;
    (canonical && !name.is_empty()).then_some((topic, publisher, name))
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    #[test]
    fn a_member_goes_by_its_display_name_or_its_short_id() {
        let (named, unnamed, gone) = (
            SecretKey::from_bytes(&[1; 32]).public(),
            SecretKey::from_bytes(&[2; 32]).public(),
            SecretKey::from_bytes(&[3; 32]).public(),
        );
        let mut state = RoomState::default();
        state.members.insert(
            named,
            RoomMember {
                display_name: Some("ada".into()),
                ..Default::default()
            },
        );
        state.members.insert(unnamed, RoomMember::default());
        assert_eq!(state.member_name(named), "ada");
        assert_eq!(state.member_name(unnamed), unnamed.fmt_short().to_string());
        assert_eq!(state.member_name(gone), gone.fmt_short().to_string());
    }

    #[test]
    fn a_member_whose_session_closed_is_not_present() {
        let member = |connection| RoomMember {
            connection,
            ..Default::default()
        };
        assert!(member(MemberConnection::Unknown).is_present());
        assert!(member(MemberConnection::Connected).is_present());
        let since = Instant::now();
        assert!(!member(MemberConnection::Disconnected { since }).is_present());
    }

    #[test]
    fn a_room_path_names_topic_and_publisher() {
        let topic = TopicId::from_bytes([7; 32]);
        let publisher = SecretKey::from_bytes(&[3; 32]).public();
        let path = room_path(topic, publisher, "cam");
        assert_eq!(path, format!("rooms/{publisher}/{topic}/cam"));
        assert!(publish_scope(publisher).matches(&path));
        assert!(!publish_scope(SecretKey::from_bytes(&[4; 32]).public()).matches(&path));
    }

    #[test]
    fn the_rooms_layout_owns_what_it_scopes() {
        let topic = TopicId::from_bytes([5; 32]);
        let (member, other) = (
            SecretKey::from_bytes(&[6; 32]).public(),
            SecretKey::from_bytes(&[7; 32]).public(),
        );
        let scope = RoomPaths::all().owned_paths(&member);
        for name in ["cam", "cam/hd"] {
            let path = room_path(topic, member, name);
            assert!(scope.matches(&path), "{path}");
            assert_eq!(RoomPaths::all().owner_of(&path), Some(member), "{path}");
            assert!(
                !RoomPaths::all().owned_paths(&other).matches(&path),
                "{path}"
            );
        }
        assert_eq!(
            RoomPaths::all().owner_of(&format!("live/{member}/cam")),
            None
        );
    }

    #[test]
    fn the_live_and_room_paths_compose() {
        use iroh_live_node::{
            LivePaths, SessionRequest,
            policy::{Event, PeerRequest, Policy, PublishOwnPaths},
        };

        let both = (LivePaths::default(), RoomPaths::all());
        let (peer, other) = (
            SecretKey::from_bytes(&[8; 32]).public(),
            SecretKey::from_bytes(&[9; 32]).public(),
        );
        let granted = both.grant_for(&peer);
        assert!(granted.allows_publish(&format!("live/{peer}/cam")));
        assert!(granted.allows_publish(&format!("rooms/{peer}/topic/cam")));
        assert!(!granted.allows_publish(&format!("rooms/{other}/topic/cam")));
        assert!(!granted.allows_publish(&format!("live/{other}/cam")));
        let request = PeerRequest::new(peer, SessionRequest::default(), Event::Connect);
        let decided = n0_future::future::block_on(Policy::decide(&PublishOwnPaths(both), &request))
            .expect("admitted")
            .grant;
        assert_eq!(decided, granted);
    }

    #[test]
    fn a_room_path_parses_back() {
        let topic = TopicId::from_bytes([3; 32]);
        let publisher = SecretKey::from_bytes(&[4; 32]).public();
        let path = room_path(topic, publisher, "cam/hd");
        assert_eq!(parse_room_path(&path), Some((topic, publisher, "cam/hd")));
        assert_eq!(
            parse_room_path(&format!("rooms/{publisher}/{topic}/")),
            None
        );
        assert_eq!(
            parse_room_path(&format!("rooms/{publisher}/topic/cam")),
            None
        );
        assert_eq!(
            parse_room_path(&format!("live/{publisher}/{topic}/cam")),
            None
        );
        let upper = publisher.to_string().to_uppercase();
        assert_eq!(parse_room_path(&format!("rooms/{upper}/{topic}/cam")), None);
    }
}
