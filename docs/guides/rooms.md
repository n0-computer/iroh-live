# Run a room

A room holds several members over a gossip topic. Each member publishes into
the room and plays the others. [Calls and rooms](calls-and-rooms.md)
explains the model.

## In short

```sh
irl room --display-name alice
irl room --display-name bob <TICKET>
```

```rust,no_run
# use iroh_live::{Publication, RoomsNode, media::{LocalBroadcast, RoomExt}, rooms::RoomTicket};
# async fn run(live: &RoomsNode) -> Result<(), Box<dyn std::error::Error>> {
let room = live.rooms.join(&RoomTicket::generate(), Some("ada".into())).await?;
println!("room ticket: {}", room.ticket());
// The members read it while `cam` lives. Fill it with sources as in any broadcast.
let cam: Publication<LocalBroadcast> = room.publish("cam")?.build()?;
# drop(cam);
# Ok(())
# }
```

## With `irl`

```sh
irl room --display-name alice           # opens a new room, prints its ticket
irl room --display-name bob <TICKET>    # joins it
```

The window shows the others in a grid and has a chat panel. Pass on the
ticket that the newest window prints, since it lists the newest member as a
bootstrap member.

> [!WARNING]
> A room ticket is a secret. Anyone who has it can join the room and watch its
> members, so share it only with the people you invite.

## From Rust

Rooms need the `rooms` feature. `RoomsNode::bind` binds an endpoint and
sets up a node for rooms on it. The node lets peers publish at their own
live paths, which calls need, and the router accepts both the node's
sessions and the rooms' gossip. Each room runs on a
[peer group](../concepts/peer-groups.md), which lets its members publish at
their own room paths. Joining a room this node is in already returns that
room. `RoomsNode::shutdown` leaves every joined room, which tells the other
members at once, and then shuts the node and the router down. Dropping the
last `Room` handle leaves that room in the background, and the shutdown
waits for such leaves too.

This program creates a room, prints its ticket, publishes the test pattern
with its beeps, and plays the first broadcast another member announces. Pass
a ticket to join instead.

```rust,no_run
use iroh::Watcher;
use iroh_live::{
    EndpointConfig, Publication, RoomsNode,
    media::{LocalBroadcast, MediaSpec, PlayerConfig, RoomExt},
    rooms::RoomTicket,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Members dial in over gossip and moq.
    let live = RoomsNode::bind(EndpointConfig::from_env()?).await?;
    let ticket = match std::env::args().nth(1) {
        Some(ticket) => ticket.parse()?,
        None => RoomTicket::generate(),
    };
    let room = live.rooms.join(&ticket, Some("ada".into())).await?;
    println!("room ticket: {}", room.ticket());

    let cam: Publication<LocalBroadcast> = room.publish("cam")?.build()?;
    cam.broadcast().set_media(MediaSpec::test()).await?;

    let mut state = room.state();
    let (peer, name) = loop {
        let found = state.get().members.iter().find_map(|(peer, member)| {
            member
                .broadcasts
                .iter()
                .next()
                .map(|name| (*peer, name.clone()))
        });
        if let Some(found) = found {
            break found;
        }
        state.updated().await?;
    };
    let player = room.remote_broadcast(peer, &name).play(PlayerConfig::default())?;
    let mut frames = player.video_frames();
    while let Some(frame) = frames.next().await {
        println!("{peer} {name}: {}", frame.size());
    }
    live.shutdown().await;
    Ok(())
}
```

An application that builds its own node and router declares the rooms peer
area, `RoomService::peer_area()`, in its config, and each room's peer group
grants its members their spots there. It creates the service with
`RoomService::new(&node)`, which fails on a node without that declaration,
and mounts it with `RoomService::mount` next to `Node::mount`.

```rust,no_run
# use iroh_live::{Node, NodeConfig, PeerAreas, rooms::RoomService};
# fn run(endpoint: iroh::Endpoint) -> Result<(), Box<dyn std::error::Error>> {
let areas = PeerAreas::default().with_area(RoomService::peer_area())?;
let node = Node::new(endpoint, NodeConfig::default().with_peer_areas(areas)?);
let rooms = RoomService::new(&node)?;
# drop(rooms);
# Ok(())
# }
```
 A node that joins a room without
`RoomService::mount` logs a warning, since the other members cannot reach its
gossip.

## Membership

`Room::state()` watches a `RoomState`: every other member, its display name,
the names of its broadcasts, and its connection. A slow reader sees the
latest state and no backlog. To show "joined" and "left", compare two states.
`RoomState::member_name(id)` gives the name to show for a member: its
display name, or its short endpoint id when it announced none or is no
longer listed.

A member renews its announcement every 30 seconds, and its lease runs out two
minutes after the last renewal. Other members check for expired leases every
10 seconds. So a member that stops renewing drops out 2:00 to 2:10 after its
last renewal, which is 2:00 to 2:40 after it went away. A member that calls
`Room::leave()` drops out at once. Lease times use the member's own clock,
so a member whose clock is more than two minutes behind is never seen.

A member that crashes or loses its network stays listed until its lease runs
out. `RoomMember::connection` tells sooner whether the member is still there.
It reads the node's direct sessions, dialed or accepted, and has three states:

- `Connected`: a direct session with the member is open.
- `Disconnected { since }`: the last direct session with the member closed,
  and none is open. A new session makes the member `Connected` again.
- `Unknown`: this node had no direct session with the member while it was
  listed. This is the case for a member that nobody subscribed to in either
  direction, and for one reached only through a media relay.

A member whose process exits closes its sessions, so it turns `Disconnected`
at once. A crash or a network loss closes nothing, so the session ends only
after the QUIC idle timeout, 30 seconds by default. A session that this node
closes itself also counts.

For a grid, stop retrying a `Disconnected` member's broadcasts, or show its
tile as gone, and keep `Unknown` members as they are. Gossip still removes the
member when its lease runs out.

## Publishing and subscribing

`Room::publish(name)` returns the publish builder of the room's peer group.
It puts the broadcast at `rooms/<room id>/<endpoint id>/<name>`, where only
the room's members can read it. The room id is derived from the ticket's
secret, and reveals neither the secret nor the gossip topic.
`Room::path_for(member, name)` names a member's broadcast. A member that
leaves or expires loses the path at once. The name stays in this member's
announcement while the `Publication` lives.

`room.publish(name)?.build_value::<T>(track)` publishes state the members share,
such as presence or a game, as a broadcast with one latest-value JSON track
and no media catalog. `Room::member_values::<T>(name, track)` reads it from
every member that publishes it, as `MemberValue { member, value }` updates,
with `None` once a member stops. It reads a member again when its
subscription ends, skips a value that does not decode, and stops reading a
member whose broadcast has no such track. For one member,
`room.subscribe(peer, name).await?.value_track::<T>(track)` reads the track
directly.

`Room::subscribe(peer, name)` dials the member if needed, and reads the
broadcast over the session with that member, or with a trusted media relay
(see [Limits](#limits)), so no other peer can stand in for it. It waits until the room state lists the peer and the member
announces the name, so bound the wait with a timeout. Leaving the room
revokes the members' room paths on this node, which ends the subscriptions.

`Room::subscriptions(peer, name)` subscribes to one member's broadcast, and
again after each end of the subscription while the member lists the name,
such as when the member restarts its broadcast or the session with it fails.
After a subscription that failed or closed early, it waits first, from two
seconds up to sixteen, since a member that vanished stays listed for minutes.
It ends once the member stops listing the name.

`Room::for_each_member(name, task)` runs a task for each member that
publishes `name`, aborts it once the member no longer does, and returns the
handle that keeps the tasks running. `member_values` and the chat build on it
and on `subscriptions`, and an application can read its own tracks the same
way. None of these keep the room joined: they stop once its last `Room`
handle drops.

For media, `room.remote_broadcast(peer, name)`, from `iroh_live::media::RoomExt`, returns
a `RemoteBroadcast` at once, without waiting for the member. A member can end
a broadcast and publish it again before its announcement changes, and a
session with it can fail, while the room state stays the same. The watched
broadcast follows the member through `Room::subscriptions`, and its players
switch to each new subscription. It closes once the member stops listing the
name, or the room is left, so a grid drops the tiles whose broadcast closed.
A member that never lists the name leaves the watched broadcast waiting.
`RemoteBroadcast::catalog_missing` tells a broadcast without a media catalog,
such as one of `build_value`, apart from one whose catalog is late.
`iroh-live-cli/src/room.rs` does this.

## Limits

- Rooms have no admission of their own. The ticket is a bearer secret:
  anyone who has it can join, announce itself, and read the members' room
  broadcasts. Share it only with the people you invite.
- A member that shows everyone subscribes to every other member, and no
  server mixes the media. Without a trusted media relay every member sends its
  media to each other member, so such rooms suit small groups.
- Members send room broadcasts only to media relays they attached as
  trusted for the room's root
  (`MediaRelayConfig::with_trusted_prefix(ticket.room_id().prefix())`), which
  fan them out to larger rooms. Reads under the room's root then take a
  member's session or a trusted relay's, only for the paths of members, and
  never a route another media relay announces at a room path. [Peer groups](../concepts/peer-groups.md#trusted-media-relays)
  says what a trusted relay has to enforce. `iroh-live-relay` is one, since
  it declares `rooms/{group}/{peer}` and keeps each member to its spot, when
  each member presents a token for the room (see
  [its reference](../reference/relay.md#rooms)).
- If every member listed in a ticket is offline, joining succeeds, but the
  room stays empty until another member reaches this one.

## Chat

A room carries only broadcasts, so chat is one more broadcast.
`rooms::chat::Chat::new(&room)` publishes this member's chat as a broadcast
named `chat` and reads every other member's. `Chat::send` sends a message,
and `Chat::recv` returns the next one another member sent. `Chat::split`
parts it into a `Writer` and the `Messages`, for an application that sends
from one place and receives in another. The `chat` track holds a JSON window of the last ten seconds of
messages, the format `@moq/room` reads, and `irl room` uses it for its chat
panel.

## Where to go next

- [Watch a broadcast and render it](watch.md) draws each member's frames.
- [Make a one-to-one call](call.md) for two people.
