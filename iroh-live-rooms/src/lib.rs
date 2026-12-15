//! Multi-party rooms over iroh gossip and MoQ.
//!
//! A room is a gossip topic. Its members announce themselves and the names of
//! the broadcasts they publish into the room. [`Rooms`] owns the gossip
//! instance, and [`Rooms::join`] returns a [`Room`]. Each room runs on a
//! [`PeerGroup`](iroh_live_node::peer_group::PeerGroup) at `rooms/<room id>`,
//! and the room sets the peer group's member list. Its membership is a
//! watched [`RoomState`], and [`Room::subscribe`] reads a member's broadcast
//! on demand. The rooms know nothing of what the broadcasts carry, apart
//! from [`chat`], a text chat every member can publish next to its media,
//! and a broadcast of one latest-value JSON track for state the members
//! share, which `room.publish(name)?.build_value(track)` publishes and
//! [`Room::read_values`] reads from every member. Both build on
//! [`Room::for_each_member`] and [`Room::subscriptions`].
//!
//! A member stays in the room while its gossip lease holds. It renews the
//! lease every thirty seconds, and drops out two minutes after the last
//! renewal, give or take ten seconds, or at once when it leaves.
//!
//! A member that goes away without leaving stays listed until its lease runs
//! out. Its [`MemberConnection`] tells sooner: a member turns
//! [`Disconnected`](MemberConnection::Disconnected) once the last direct
//! session between this node and it closes. A member this node never had a
//! direct session with is [`Unknown`](MemberConnection::Unknown), since only
//! the lease can tell whether it is still there.
//!
//! Room broadcasts are private to the members. [`Room::publish`] places a
//! broadcast at `rooms/<room id>/<member>/<name>` with the membership as its
//! audience, and a member that leaves loses the paths. The [`RoomId`] is
//! derived from the ticket's secret and reveals neither the secret nor the
//! gossip topic. [`Room::subscribe`] reads each member over the session with
//! that member, or with a media relay trusted under the room's root, so no
//! other peer can stand in for it.
//!
//! A room ticket is a bearer secret. Anyone who holds it can join the room,
//! read every member's broadcasts and publish into the room. Share it only
//! with the people you want in the room, over a channel you trust.
//!
//! The room's peer group lets each member publish at its own room paths,
//! `rooms/<room id>/<member>/`, so the node needs nothing in its config for
//! rooms. For larger rooms, attach a media relay
//! [trusted](iroh_live_node::RelayConfig::trusted_roots) under
//! [`RoomId::prefix`], such as `iroh-live-relay` with a token for the room,
//! as long as it lets only identified clients publish under `rooms/`.
//! Members then send their room broadcasts to it, and it fans them out to
//! every client its operator lets read the room.
//!
//! ```no_run
//! # async fn example(node: iroh_live_node::Node)
//! # -> Result<(), Box<dyn std::error::Error>> {
//! use iroh_live_node::Publication;
//! use iroh_live_rooms::{RoomTicket, Rooms};
//!
//! let rooms = Rooms::new(&node);
//! // Mount the service with `rooms.mount(router_builder)`.
//! let room = rooms
//!     .join(&RoomTicket::generate(), Some("ada".into()))
//!     .await?;
//! // Published while `_cam` lives. Fill it with tracks, or build a
//! // `LocalBroadcast` in it instead.
//! let _cam: Publication = room.publish("cam")?.build()?;
//!
//! let mut state = room.state();
//! # use n0_watcher::Watcher;
//! let room_state = state.get();
//! for (peer, member) in &room_state.members {
//!     for name in &member.broadcasts {
//!         let subscription = room.subscribe(*peer, name).await?;
//!         # drop(subscription);
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! A member can end a broadcast and publish it again, or briefly drop this
//! node from its membership, without [`RoomState`] changing. So watch each
//! subscription for its end, and subscribe again while the state still lists
//! the broadcast. [`Room::subscriptions`] does this, and for media,
//! `iroh_live::media::RoomExt::watch` builds on it.
//!
//! [`Rooms::join`] and [`Room::subscribe`] are cancellation safe: a dropped
//! `join` leaves the topic, and a dropped `subscribe` leaves its dial running.
//! [`Room::leave`] and [`Rooms::shutdown`] are not. Both are idempotent: call
//! again to finish. Concurrent calls of [`Rooms::shutdown`] wait for the same
//! shutdown.

#![forbid(unsafe_code)]

mod actor;
pub mod chat;
mod members;
mod room;
mod rooms;
mod ticket;

pub use self::{
    members::{MemberSubscriptions, MemberValue, MemberValues},
    room::{MemberConnection, Room, RoomMember, RoomState},
    rooms::{ALPN, Error, Rooms},
    ticket::{RoomId, RoomTicket},
};
