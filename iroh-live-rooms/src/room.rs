//! The room handle, and the paths of room broadcasts.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    time::Instant,
};

use iroh::EndpointId;
use iroh_gossip::TopicId;
use iroh_live_node::{
    Audience, Error as NodeError, LivePaths, Node, PathConvention, PathOwnership, PublishBuilder,
    Subscription,
};
use moq_net::{Path, Prefixes};
use n0_error::e;
use n0_watcher::{Watchable, Watcher};
use tokio::sync::{mpsc, oneshot};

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
/// members are told and this member's room broadcasts reach nobody from
/// then on, within seconds even if every other member is gone.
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
    ///
    /// Shared with the earlier joins of the room on the same
    /// [`Rooms`](crate::Rooms), so a broadcast published before a leave
    /// reaches the members of the room joined again.
    pub(crate) members: Watchable<BTreeSet<EndpointId>>,
    /// Asks the actor to leave, and hears back once it did.
    #[debug(skip)]
    pub(crate) leave: mpsc::Sender<oneshot::Sender<()>>,
    /// The name this member announces.
    pub(crate) display_name: Watchable<Option<String>>,
    /// Set once the actor has stopped.
    pub(crate) done: Watchable<bool>,
    /// Asks the actor to resubscribe to its gossip map, and hears back once it did.
    #[cfg(feature = "test-util")]
    #[debug(skip)]
    pub(crate) restart_map: mpsc::Sender<oneshot::Sender<()>>,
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

    /// Publishes `name` into the room, to its members only.
    ///
    /// The path is `rooms/<this member>/<topic>/<name>`, and the audience is
    /// the room's membership as it changes. Build the broadcast with the
    /// returned builder, such as `room.publish("cam")?.build::<LocalBroadcast>()`,
    /// or `build_value` for a latest-value JSON track that members read with
    /// [`read_values`](Self::read_values). The other members see `name` in
    /// [`RoomState`] while the [`Publication`](iroh_live_node::Publication) lives, and it leaves the room
    /// once the last handle drops. Leaving the room, or dropping its last
    /// handle, empties the audience until the room is joined again.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Left`] once the room was left, and with
    /// [`Error::Node`] for a name that is empty or holds a `/`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(room: iroh_live_rooms::Room) -> Result<(), Box<dyn std::error::Error>> {
    /// use iroh_live_node::Publication;
    ///
    /// // rooms/<this member>/<topic>/cam, for the members only.
    /// let cam: Publication = room.publish("cam")?.build()?;
    /// let presence = room.publish("presence")?.build_value::<String>("status")?;
    /// presence.broadcast().update(&"typing".to_owned())?;
    /// # drop(cam);
    /// # Ok(())
    /// # }
    /// ```
    pub fn publish(&self, name: &str) -> Result<PublishBuilder<'_>, Error> {
        if self.inner.done.get() {
            return Err(e!(Error::Left));
        }
        let path = InRoom(self.inner.ticket.topic_id()).path_for(self.inner.node.id(), name)?;
        Ok(self
            .inner
            .node
            .publish_at(path)
            .audience(Audience::Peers(self.inner.members.clone())))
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
    /// not let the member publish at its [`member_paths`](crate::member_paths),
    /// or the session ends before the member announces `name`.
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
    /// Tells the other members, and empties the audience of this member's
    /// room broadcasts, which then reach nobody. Drop their publications to
    /// unpublish them. Subscriptions made with [`subscribe`](Self::subscribe)
    /// stay open, so drop them too. Returns within seconds even if every other member is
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

    /// Returns whether the room is leaving or has left.
    ///
    /// The actor closes its inbox once it stops reading requests.
    pub(crate) fn is_leaving(&self) -> bool {
        self.leave.is_closed() || self.done.get()
    }

    /// Returns the names this member publishes into the room.
    ///
    /// They are the node's publications under `rooms/<me>/<topic>/`.
    pub(crate) fn local_names(&self) -> BTreeSet<String> {
        let topic = self.ticket.topic_id();
        self.node
            .publications()
            .get()
            .iter()
            .filter_map(|path| {
                let (in_topic, member, name) = parse_room_path(path.as_str())?;
                (in_topic == topic && member == self.me).then(|| name.to_owned())
            })
            .collect()
    }
}

/// The first segment of every room path.
const ROOT: &str = "rooms";

/// Returns the ownership rule of room broadcasts: a member owns `rooms/<member id>`.
///
/// A room broadcast's path is `rooms/<member>/<topic>/<name>`, which names
/// the member before the topic, so one prefix covers every room it is in.
/// A node that runs rooms lets every peer publish there, as `RoomsNode` in
/// `iroh-live` does with
/// `with_policy(PublishOwnPaths((LivePaths::default(), member_paths())))`.
#[must_use]
pub fn member_paths() -> LivePaths {
    LivePaths::with_root(ROOT.parse().expect("a valid prefix"))
}

/// Places a name in one room, at `rooms/<publisher>/<topic>/<name>`.
#[derive(Debug)]
struct InRoom(TopicId);

impl PathConvention for InRoom {
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, NodeError> {
        if name.is_empty() || name.contains('/') {
            return Err(e!(NodeError::InvalidName {
                name: name.to_owned()
            }));
        }
        Path::new(&room_path(self.0, publisher, name)).map_err(|_| {
            e!(NodeError::InvalidPath {
                path: name.to_owned()
            })
        })
    }
}

/// A room path belongs to the member it names, as in [`member_paths`].
impl PathOwnership<EndpointId> for InRoom {
    fn domain(&self) -> Prefixes {
        member_paths().domain()
    }

    fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
        member_paths().owned_paths(peer)
    }

    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        member_paths().owner_of(path)
    }
}

/// Returns the path a room broadcast lives at: `rooms/<publisher>/<topic>/<name>`.
pub(crate) fn room_path(topic: TopicId, publisher: EndpointId, name: &str) -> String {
    format!("{ROOT}/{publisher}/{topic}/{name}")
}

/// Returns the topic, publisher and name of a room broadcast's path.
///
/// Returns `None` for any other path, and for a topic or publisher that is
/// not spelled canonically.
fn parse_room_path(path: &str) -> Option<(TopicId, EndpointId, &str)> {
    let (publisher_str, rest) = path
        .strip_prefix(ROOT)?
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

    /// A room path lies in its member's own paths and in no other member's.
    #[test]
    fn a_room_path_names_topic_and_publisher() {
        let topic = TopicId::from_bytes([7; 32]);
        let (publisher, other) = (
            SecretKey::from_bytes(&[3; 32]).public(),
            SecretKey::from_bytes(&[4; 32]).public(),
        );
        let path = InRoom(topic).path_for(publisher, "cam").expect("a path");
        assert_eq!(path.as_str(), format!("rooms/{publisher}/{topic}/cam"));
        assert!(
            member_paths()
                .owned_paths(&publisher)
                .matches(path.as_str())
        );
        assert!(!member_paths().owned_paths(&other).matches(path.as_str()));
        assert_eq!(member_paths().owner_of(path.as_str()), Some(publisher));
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
