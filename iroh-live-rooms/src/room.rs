//! The room handle, and the path convention of room broadcasts.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    time::Instant,
};

use iroh::EndpointId;
use iroh_gossip::TopicId;
use iroh_live_node::{
    Audience, Error as NodeError, Node, PathConvention, PathOwnership, PublishBuilder, Subscription,
};
use moq_net::{Path, Prefix, Prefixes};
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
    /// returned builder, such as `room.publish("cam").build::<LocalBroadcast>()`,
    /// or `build_value` for a latest-value JSON track that members read with
    /// [`read_values`](Self::read_values). The other members see `name` in
    /// [`RoomState`] while the [`Publication`](iroh_live_node::Publication) lives, and it leaves the room
    /// once the last handle drops. Once the room is left, the broadcast
    /// reaches nobody, and so it does once the room's last handle drops.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(room: iroh_live_rooms::Room) -> Result<(), Box<dyn std::error::Error>> {
    /// use iroh_live_node::Publication;
    ///
    /// // rooms/<this member>/<topic>/cam, for the members only.
    /// let cam: Publication = room.publish("cam").build()?;
    /// let presence = room.publish("presence").build_value::<String>("status")?;
    /// presence.broadcast().update(&"typing".to_owned())?;
    /// # drop(cam);
    /// # Ok(())
    /// # }
    /// ```
    pub fn publish(&self, name: &str) -> PublishBuilder<'_> {
        self.inner
            .node
            .publish(name)
            .paths(RoomPaths::in_room(self.inner.ticket.topic_id()))
            .audience(Audience::Peers(self.inner.members.clone()))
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

impl Drop for Inner {
    /// Empties the audience of this member's room broadcasts.
    ///
    /// The actor empties it as it stops. This covers an actor that did not
    /// get there, such as one that panicked. The publications stay while
    /// their handles live, and reach nobody.
    fn drop(&mut self) {
        self.members.set(BTreeSet::new()).ok();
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

/// The paths of room broadcasts, `rooms/<member>/<topic>/<name>`.
///
/// [`in_room`](Self::in_room) is the convention of one room, which
/// [`Room::publish`] places its broadcasts with. [`all`](Self::all) is the
/// ownership rule over every room: a member owns `rooms/<member>`, which
/// names it before the topic so that one prefix covers every room it is in.
/// A node that runs rooms lets every peer publish there, with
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
    ///
    /// Naming a broadcast with it fails, since it names no room.
    #[must_use]
    pub fn all() -> Self {
        Self { topic: None }
    }

    /// Returns the convention of the room with `topic`.
    ///
    /// As an ownership rule, a member owns `rooms/<member>/<topic>`.
    #[must_use]
    pub fn in_room(topic: TopicId) -> Self {
        Self { topic: Some(topic) }
    }
}

impl PathConvention for RoomPaths {
    /// Returns `rooms/<publisher>/<topic>/<name>`.
    ///
    /// Fails with [`InvalidPath`](iroh_live_node::Error::InvalidPath) for
    /// [`RoomPaths::all`], which names no room, and for a name that makes no
    /// valid path.
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, NodeError> {
        let invalid = || {
            e!(NodeError::InvalidPath {
                path: name.to_owned()
            })
        };
        let topic = self.topic.ok_or_else(invalid)?;
        Path::new(&room_path(topic, publisher, name)).map_err(|_| invalid())
    }
}

impl PathOwnership<EndpointId> for RoomPaths {
    /// Returns `rooms`, or `rooms` for the one room too: a member's paths
    /// across rooms share `rooms/<member>`.
    fn domain(&self) -> Prefixes {
        Prefixes::from(Self::ROOT.parse::<Prefix>().expect("a valid prefix"))
    }

    fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
        let scope = publish_scope(*peer);
        match self.topic {
            None => Prefixes::from(scope),
            Some(topic) => Prefixes::from(
                format!("{scope}/{topic}")
                    .parse::<Prefix>()
                    .expect("a topic is a valid path segment"),
            ),
        }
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
    fn the_room_paths_own_what_they_give() {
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
            Grant, LivePaths, SessionRequest,
            policy::{Event, PeerRequest, Policy, PublishOwnPaths},
        };

        let both = (LivePaths::default(), RoomPaths::all());
        let (peer, other) = (
            SecretKey::from_bytes(&[8; 32]).public(),
            SecretKey::from_bytes(&[9; 32]).public(),
        );
        let granted = Grant::publish_under(both.owned_paths(&peer));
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
    fn one_room_names_and_owns_its_own_paths() {
        let (topic, other_topic) = (TopicId::from_bytes([1; 32]), TopicId::from_bytes([2; 32]));
        let member = SecretKey::from_bytes(&[3; 32]).public();
        let paths = RoomPaths::in_room(topic);
        let path = paths.path_for(member, "cam").expect("a path");
        assert_eq!(path.as_str(), room_path(topic, member, "cam"));
        assert_eq!(paths.owner_of(path.as_str()), Some(member));
        assert!(paths.owned_paths(&member).matches(path.as_str()));

        let elsewhere = room_path(other_topic, member, "cam");
        assert_eq!(paths.owner_of(&elsewhere), None, "another room");
        assert!(!paths.owned_paths(&member).matches(&elsewhere));
        assert_eq!(RoomPaths::all().owner_of(&elsewhere), Some(member));
    }

    #[test]
    fn all_rooms_name_no_broadcast() {
        let member = SecretKey::from_bytes(&[3; 32]).public();
        let err = RoomPaths::all()
            .path_for(member, "cam")
            .expect_err("no room to put it in");
        assert!(matches!(err, NodeError::InvalidPath { .. }), "{err:#}");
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
