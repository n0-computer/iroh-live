//! The room handle and the room state it watches.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    time::Instant,
};

use iroh::EndpointId;
use iroh_live_node::{Node, PeerGroup, PublishBuilder, Subscription, site::SiteView};
use moq_net::Path;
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
/// its last renewal, so a member that vanishes without [`Room::leave`] stays
/// listed that long. This node's direct sessions, as [`Node::sessions`] lists
/// them, tell sooner. The room's gossip connections and routes through a
/// media relay do not count.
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

/// A joined room, from [`RoomService::join`](crate::RoomService::join).
///
/// Cheap to clone. [`leave`](Self::leave) leaves the room for every clone.
/// Dropping the last clone leaves it too, in the background: the other
/// members are told, and this member's room broadcasts reach nobody from
/// then on. This takes seconds at most, even if every other member is gone.
/// [`RoomService::shutdown`](crate::RoomService::shutdown) waits for such leaves, and
/// dropping the last [`RoomService`](crate::RoomService) clone cuts them short.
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
    /// The peer group at the room's root, with the room's members as its members.
    ///
    /// The actor empties the member list as it stops, so the room's
    /// publications then reach nobody.
    pub(crate) peer_group: PeerGroup,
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
    /// Ends the room's subscription to its gossip map, as iroh-smol-kv does when the room falls behind.
    ///
    /// Returns once the room has subscribed again. Built with the `test-util`
    /// feature, so a test can check that the room state survives this.
    #[cfg(feature = "test-util")]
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

    /// Returns what the room's site forwarding plan says, as it changes.
    ///
    /// Stays empty unless the room was joined with
    /// [`JoinOptions::with_site_forwarding`](crate::JoinOptions::with_site_forwarding).
    #[must_use]
    pub fn site(&self) -> n0_watcher::Direct<SiteView> {
        self.inner.peer_group.site()
    }

    /// Asks the room's site rule again after application data it reads changed.
    ///
    /// The node does so itself only when addresses, members, hints or
    /// connections change. Call this, for example, once a rule passed with
    /// [`JoinOptions::with_site_rule`](crate::JoinOptions::with_site_rule)
    /// refuses an ingress that stalls a remote member: the reads through
    /// it, chat and values included, then move off it, to the next ingress
    /// the rule admits or to the member. Refuse every ingress you distrust,
    /// since the plan picks the next one at once.
    pub fn recheck_sites(&self) {
        self.inner.peer_group.recheck_sites();
    }

    /// Returns the path of `member`'s broadcast `name`, `rooms/<room id>/<member>/<name>`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Node`] for a name that is empty or holds a `/`, or
    /// that makes no valid path.
    pub fn path_for(&self, member: EndpointId, name: &str) -> Result<Path, Error> {
        Ok(self.inner.peer_group.path_for(member, name)?)
    }

    /// Returns a builder that publishes `name` into the room, for its members only.
    ///
    /// The broadcast lives at `rooms/<room id>/<this member>/<name>`. Every
    /// current member may read it, and a member that leaves loses access. The
    /// other members see `name` in [`RoomState`] while the
    /// [`Publication`](iroh_live_node::Publication) that the builder returns
    /// lives. They read a broadcast built with
    /// [`build_value`](PublishBuilder::build_value) with
    /// [`member_values`](Self::member_values). The builder takes no other
    /// [audience](PublishBuilder::audience): building then fails with
    /// [`PeerGroupMismatch`](iroh_live_node::Error::PeerGroupMismatch). A
    /// media relay the node trusts with the room, as the [crate docs](crate)
    /// describe, receives the broadcast too.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Left`] once the room is leaving or has left.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(room: iroh_live_rooms::Room) -> Result<(), Box<dyn std::error::Error>> {
    /// use iroh_live_node::Publication;
    ///
    /// // rooms/<room id>/<this member>/cam, for the members only.
    /// let cam: Publication = room.publish("cam")?.build()?;
    /// let presence = room.publish("presence")?.build_value::<String>("status")?;
    /// presence.broadcast().update(&"typing".to_owned())?;
    /// # drop(cam);
    /// # Ok(())
    /// # }
    /// ```
    pub fn publish(&self, name: &str) -> Result<PublishBuilder<'_>, Error> {
        if self.inner.is_leaving() {
            return Err(e!(Error::Left));
        }
        Ok(self.inner.peer_group.publish(name))
    }

    /// Subscribes to member `peer`'s broadcast `name`.
    ///
    /// Reads the broadcast over a direct session with `peer`, or through a
    /// media relay the node trusts with the room, as the [crate docs](crate)
    /// describe. No other peer can serve it in the member's place, except
    /// the site's ingress for `peer` with
    /// [site forwarding](crate::JoinOptions::with_site_forwarding) on. Waits
    /// until [`state`](Self::state) lists `peer` and the broadcast is there,
    /// however long that takes, so bound the wait. For this member's own id,
    /// reads its own publication at once.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Left`] once the room is leaving or has left, also
    /// for a call still waiting then. Fails with [`Error::Node`] if the read
    /// fails, such as when the session with `peer` ends before `peer`
    /// publishes `name`. With a trusted media relay attached, the read fails
    /// only once the media relay has not served `name` within a few seconds
    /// either.
    pub async fn subscribe(&self, peer: EndpointId, name: &str) -> Result<Subscription, Error> {
        let path = self.path_for(peer, name)?;
        let inner = &self.inner;
        let read = async {
            // The node lets a peer publish at its room paths only while the
            // room lists it. The state never lists this member, so its own
            // read does not wait.
            let mut state = inner.state.watch();
            while peer != inner.me && !state.get().members.contains_key(&peer) {
                if state.updated().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
            inner.node.subscribe(path).await
        };
        // The read belongs to this join. Leaving ends it, so a later join of
        // the same room, with its own state, cannot complete it.
        let subscription = tokio::select! {
            biased;
            () = inner.ended() => return Err(e!(Error::Left)),
            result = read => result?,
        };
        if inner.is_leaving() {
            return Err(e!(Error::Left));
        }
        Ok(subscription)
    }

    /// Sets the name other members see, or clears it.
    pub fn set_display_name(&self, name: Option<String>) {
        self.inner.display_name.set(name).ok();
    }

    /// Leaves the room for every clone of this handle.
    ///
    /// Tells the other members, and hides this member's room broadcasts from
    /// everyone. The other members can no longer publish into this node, so
    /// the subscriptions made with [`subscribe`](Self::subscribe) end too.
    /// Returns within seconds even if every other member is gone.
    /// Idempotent. Not cancellation safe: call it again to finish.
    ///
    /// A room publication this node keeps alive reaches nobody after the
    /// leave, and the members of a later join of the same room again.
    /// Unpublish or drop it to end it.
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

    /// Resolves once the room is leaving or has left, when [`is_leaving`](Self::is_leaving) turns true.
    async fn ended(&self) {
        let mut done = self.done.watch();
        let stopped = async {
            while !done.get() {
                if done.updated().await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            () = self.leave.closed() => {}
            () = stopped => {}
        }
    }

    /// Returns whether the room is leaving or has left.
    pub(crate) fn is_leaving(&self) -> bool {
        self.leave.is_closed() || self.done.get()
    }

    /// Returns the names this member publishes into the room.
    pub(crate) fn local_names(&self) -> BTreeSet<String> {
        let Ok(own) = Path::new(&format!("{}/{}", self.peer_group.root(), self.me)) else {
            return BTreeSet::new();
        };
        self.node
            .published_paths()
            .get()
            .iter()
            .filter_map(|path| {
                let rest = path.strip_prefix(&own)?;
                let mut parts = rest.parts();
                let name = parts.next()?;
                (parts.next().is_none() && !name.is_empty()).then(|| name.to_owned())
            })
            .collect()
    }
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
}
