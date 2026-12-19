# iroh-live-rooms

Multi-party rooms over [iroh-gossip](https://github.com/n0-computer/iroh-gossip)
and MoQ: groups of peers that publish broadcasts to each other, such as the
people in a video conference. The crate does not know what the broadcasts
contain. Most applications use it through `iroh_live::rooms`, which also plays
a member's broadcast as media.

A peer joins a room with a `RoomTicket`, which holds the room's secret, so
anyone with the ticket can join. `RoomService::join` returns a `Room`. With
it a member publishes broadcasts for the other members (`Room::publish`),
watches who is in the room and what each member publishes (`Room::state`),
and reads a member's broadcast (`Room::subscribe`).
`Room::subscriptions` subscribes to a member's broadcast again each time it
ends. `chat::Chat` is a text chat, and `room.publish(name)?.build_value(track)`
with `Room::member_values` shares a latest-value JSON track, for state such as
presence.

```rust,no_run
use iroh_live_node::Publication;
use iroh_live_rooms::{RoomTicket, RoomService};

# async fn run(node: iroh_live_node::Node) -> Result<(), Box<dyn std::error::Error>> {
// The node declares `RoomService::peer_area()`, as `iroh_live::RoomsNode` does.
let rooms = RoomService::new(&node)?;
// Mount it on the router with `rooms.mount(router_builder)`.
let room = rooms.join(&RoomTicket::generate(), Some("ada".into())).await?;
// Published while `_cam` lives.
let _cam: Publication = room.publish("cam")?.build()?;
# Ok(())
# }
```

A member's broadcast `cam` lives at `rooms/<room id>/<member id>/cam`. The
room keeps a peer group of `iroh-live-node` at `rooms/<room id>`, which shows
each broadcast to the members only, unless a trusted media relay is
attached, and lets each member publish only at its own spot. The node has to
declare the peer area `rooms/{group}/{peer}`, `RoomService::peer_area()`, and
`RoomService::new` fails without it.

`RoomService::shutdown`, or the router's shutdown, leaves every joined room,
which tells the other members at once, then stops the gossip.
`iroh_live::RoomsNode` sets up the node, the room service and the router in
one call, and runs this shutdown. See the crate
docs and `tests/room.rs` for the rest.

Built on [`iroh-live-node`](../iroh-live-node).

## Features

None.
