//! Multi-party rooms: groups of peers that publish broadcasts to each other.
//!
//! A room is a set of peers that share media or data, such as the people in a
//! video conference. A peer joins with a [`RoomTicket`], which holds the
//! room's secret. Anyone who holds the ticket can join the room, read every
//! member's broadcasts and publish into the room, so share it only with the
//! people you want in the room, over a channel you trust.
//!
//! [`RoomService`] is the room service of one [`Node`](iroh_live_node::Node), and
//! [`RoomService::join`] returns a [`Room`]. With it a member:
//!
//! - publishes broadcasts for the other members, with [`Room::publish`],
//! - watches who is in the room and what each member publishes, with
//!   [`Room::state`],
//! - reads a member's broadcast, with [`Room::subscribe`].
//!
//! The crate does not know what the broadcasts contain, so an application
//! fills them with media or data itself. `iroh_live::media` plays a member's
//! broadcast as audio and video. Two kinds of data are built in. [`chat`] is a
//! text chat. A broadcast with one latest-value JSON track holds state the
//! members share, such as presence: `room.publish(name)?.build_value(track)`
//! publishes it and [`Room::member_values`] reads it from every member.
//!
//! ```no_run
//! # async fn example(node: iroh_live_node::Node)
//! # -> Result<(), Box<dyn std::error::Error>> {
//! use iroh_live_node::Publication;
//! use iroh_live_rooms::{RoomService, RoomTicket};
//!
//! // The node declares the rooms peer area, as `iroh_live::RoomsNode` does.
//! let rooms = RoomService::new(&node)?;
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
//! The members find each other over an [iroh-gossip] topic that only ticket
//! holders know. Each member announces its display name and the names of its
//! broadcasts there, and renews the announcement every thirty seconds.
//! [`RoomService::mount`] adds the gossip protocol to the node's router, so other
//! members can reach this one. A member drops out of [`RoomState`] at once
//! when it leaves. A member that vanishes without leaving drops out two
//! minutes after its last renewal, give or take ten seconds. Its
//! [`MemberConnection`] tells sooner: it turns
//! [`Disconnected`](MemberConnection::Disconnected) once the last direct
//! session between this node and the member closes.
//!
//! A member's broadcast `cam` lives at the path
//! `rooms/<room id>/<member id>/cam`. The [`RoomId`] is derived from the
//! ticket's secret, and reveals neither the secret nor the gossip topic. The
//! room keeps a [`PeerGroup`] at `rooms/<room id>` whose members are the room's
//! members. The peer group shows each room broadcast to the members only,
//! unless a trusted media relay is attached as described below. The node
//! declares the peer area `rooms/{group}/{peer}`, [`RoomService::peer_area`],
//! in which each room is a group: a member publishes only at its spot
//! `rooms/<room id>/<member id>`, so no member can pose as another, and a peer
//! outside the room publishes nothing there. A member that leaves loses
//! access to the paths at once. [`RoomService::new`] fails on a node without
//! the declaration.
//!
//! [`Room::subscribe`] reads a member's broadcast over a direct session with
//! that member. A large room can use a media relay instead: a server that
//! receives each broadcast once and sends it on to every member. Attach it
//! with [`MediaRelayConfig::with_trusted_prefix`] and [`RoomId::prefix`]. The
//! node then sends its room broadcasts to the media relay, and reads the other
//! members' broadcasts through it, only those of members. Trust a media relay
//! this way only if it lets each client publish at that client's spot and
//! nowhere else.
//! `iroh-live-relay` does so while every client it lets publish under
//! `rooms/` is an identified client, one that connects over iroh with its
//! endpoint id. The media relay serves the room to every client its operator
//! lets read it, which need not be the members only.
//!
//! A member can end a broadcast and publish it again, or briefly drop this
//! node from its membership, without a change in [`RoomState`]. So watch each
//! subscription for its end, and subscribe again while the state still lists
//! the broadcast. [`Room::subscriptions`] does this, and
//! `iroh_live::media::RoomExt::watch` builds on it for media.
//!
//! [`RoomService::join`] and [`Room::subscribe`] are cancellation safe: a dropped
//! `join` leaves the topic, and a dropped `subscribe` leaves its dial running.
//! [`Room::leave`] and [`RoomService::shutdown`] are not. Both are idempotent, so
//! call them again to finish. Concurrent calls of [`RoomService::shutdown`] wait for
//! the same shutdown.
//!
//! [iroh-gossip]: https://docs.rs/iroh-gossip
//! [`PeerGroup`]: iroh_live_node::PeerGroup
//! [`MediaRelayConfig::with_trusted_prefix`]: iroh_live_node::MediaRelayConfig::with_trusted_prefix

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
    rooms::{ALPN, Error, RoomService},
    ticket::{RoomId, RoomTicket},
};
