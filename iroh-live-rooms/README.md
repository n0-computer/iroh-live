# iroh-live-rooms

Multi-party rooms over [iroh-gossip](https://github.com/n0-computer/iroh-gossip)
and MoQ. Media-free: nothing here knows what a room's broadcasts carry.

Use it when several peers share a space. A room is a gossip topic, and its
members announce themselves and the broadcasts they publish. `Rooms::join`
returns a `Room` with its membership as a watched `RoomState`. `Room::publish`
places a broadcast at `rooms/<member>/<topic>/<name>` visible to the members
only, and `Room::subscribe` reads a member's broadcast on demand.
`room.publish(name)?.build_value(track)` publishes state the members share as
one latest-value JSON track, with no media catalog, and `Room::read_values`
reads it from every member. `Room::for_each_member` runs a task for each member
that publishes a name, and `Room::subscriptions` subscribes to one member's
broadcast again after each end. `chat::Chat` publishes and reads the room's
text chat. Most applications get this through `iroh_live::rooms`.

```rust,no_run
use iroh_live_node::Publication;
use iroh_live_rooms::{RoomTicket, Rooms};

# async fn run(node: iroh_live_node::Node) -> Result<(), Box<dyn std::error::Error>> {
let rooms = Rooms::new(&node);
// Mount it on the router with `rooms.mount(router_builder)`.
let room = rooms.join(&RoomTicket::generate(), Some("ada".into())).await?;
// Published while `_cam` lives.
let _cam: Publication = room.publish("cam")?.build()?;
# Ok(())
# }
```

The node has to let each peer publish at its room paths, `member_paths()`.
`NodeConfig::default().with_policy(PublishOwnPaths((LivePaths::default(), member_paths())))`
does that.
`Rooms::leave_all` leaves every joined room, which tells the other members
at once. `Rooms::shutdown`, or the router's shutdown through the handler, then
stops the gossip and every room joined on it. `iroh_live::RoomsNode` sets up
the node, the service and the router in one call, and runs this shutdown. See
the crate docs and `tests/room.rs` for the rest.

Built on [`iroh-live-node`](../iroh-live-node).

## Features

None.
