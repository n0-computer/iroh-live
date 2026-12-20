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
sets up a node for rooms on it, with the default config plus the rooms peer
area, and a router that accepts both the node's sessions and the rooms'
gossip. Joining a room that this node is in already returns that room.
`RoomsNode::shutdown` leaves every joined room, which tells the other members
at once, and then shuts the node and the router down. Dropping the last
`Room` handle leaves that room in the background, and the shutdown waits for
such leaves too.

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

An application with its own node and router declares the rooms peer area,
`RoomService::peer_area()`, in its config, since `RoomService::new(&node)`
fails on a node without it:

```rust,no_run
# use iroh_live::{Node, NodeConfig, rooms::RoomService};
# fn run(endpoint: iroh::Endpoint) -> Result<(), Box<dyn std::error::Error>> {
let node = Node::new(endpoint, NodeConfig::default().with_peer_area(RoomService::peer_area())?);
let rooms = RoomService::new(&node)?;
# drop(rooms);
# Ok(())
# }
```

Mount the service with `RoomService::mount` next to `Node::mount`. A node
that joins a room without it logs a warning, since the other members cannot
reach its gossip.

## Membership

`Room::state()` watches a `RoomState`: every other member, with its display
name, the names of its broadcasts and its connection. A slow reader sees the
latest state and no backlog, so compare two states to show "joined" and
"left". `RoomState::member_name(id)` gives the name to show for a member: its
display name, or its short endpoint id when it announced none or is no
longer listed.

A member renews its announcement every 30 seconds, and the gossip map drops
expired leases every 30 seconds. So a member that stops renewing drops out
two to two and a half minutes after its last renewal, while one that calls
`Room::leave()` drops out at once. Lease times use the member's own clock, so
a member whose clock is more than two minutes behind is never seen.

`RoomMember::connection` tells sooner whether a member is still there. It
reads the node's direct sessions, dialed or accepted, and has three states:

- `Connected`: a direct session with the member is open.
- `Disconnected { since }`: the last direct session with the member closed,
  from either side, and none is open. A new session makes the member
  `Connected` again.
- `Unknown`: this node had no direct session with the member while it was
  listed, as for a member that nobody subscribed to in either direction, or
  one reached only through a media relay.

A member whose process exits closes its sessions, so it turns `Disconnected`
at once, while a crash or a network loss shows only after the QUIC idle
timeout, 30 seconds by default. `RoomMember::is_present()` counts a
`Disconnected` member out. A grid stops retrying such a member's broadcasts,
or shows its tile as gone, and keeps `Unknown` members until gossip drops
them.

## Publishing and subscribing

`Room::publish(name)` returns the publish builder of the room's
[peer group](../concepts/peer-groups.md), which puts the broadcast at
`rooms/<room id>/<endpoint id>/<name>`, where only the room's members can
read it. It takes no other audience: `.audience(..)` with another one makes
`build` fail with `PeerGroupMismatch`. The room id derives from the ticket's
secret, and reveals neither the secret nor the gossip topic.
`Room::path_for(member, name)` names a member's broadcast. The name stays in
this member's announcement while the `Publication` lives, and a member that
leaves or expires loses the path at once.

`room.publish(name)?.build_value::<T>(track)` publishes state the members
share, such as presence or a game, as a broadcast with one latest-value JSON
track and no media catalog. `Room::member_values::<T>(name, track)` reads it from
every member that publishes it, as `MemberValue { member, value }` updates,
with `None` once a member stops. It reads a member again when its
subscription ends, skips a value that does not decode, and stops reading a
member whose broadcast has no such track. For one member,
`room.subscribe(peer, name).await?.value_track::<T>(track)` reads the track
directly.

`Room::subscribe(peer, name)` dials the member if needed, and reads the
broadcast over the session with that member, or with a trusted media relay
(see [Limits](#limits)), so no other peer can stand in for it. The one
exception is site forwarding, where the member at this node's site that
pulls the remote member's broadcasts serves them, chat and values included,
and so can alter them. Chat and values read with `Via::Any`, so an ingress
that stalls a remote member mutes them until a rule passed with
`JoinOptions::with_site_rule` refuses that ingress and the application calls
`Room::recheck_sites`, see [Trust](../concepts/peer-groups.md#trust). It waits
until the room state lists the peer and the member announces the name, so
bound the wait with a timeout. Leaving
the room revokes the members' room paths on this node, which ends the
subscriptions.

`Room::subscriptions(peer, name)` subscribes to one member's broadcast, and
again after each end of the subscription while the member lists the name,
such as when the member restarts its broadcast or the session with it fails.
After a subscription that failed or closed early, it first waits two
seconds, doubling up to sixteen, since a member that vanished stays listed
for minutes. It ends once the member stops listing the name.

`Room::for_each_member(name, task)` runs a task for each member that
publishes `name`, aborts it once the member no longer does, and returns the
handle that keeps the tasks running. `member_values` and the chat build on it
and on `subscriptions`, and an application can read its own tracks the same
way. None of these keep the room joined: they stop once its last `Room`
handle drops.

For media, `room.remote_broadcast(peer, name)`, from
`iroh_live::media::RoomExt`, returns a `RemoteBroadcast` at once. It follows
the member through `Room::subscriptions`, so its players switch to each new
subscription when the member restarts the broadcast or a session fails, even
while the room state stays the same. It waits as long as the member never
lists the name, and closes once the member stops listing it, the room is
left or its last handle drops, so a grid drops the tiles whose broadcast
closed. `RemoteBroadcast::catalog_missing` tells a broadcast without a media
catalog, such as one of `build_value`, apart from one whose catalog is late.
`iroh-live-cli/src/room.rs` builds its grid this way.

## Limits

- Rooms have no admission of their own beyond the ticket: anyone who has it
  can join, announce itself, and read the members' room broadcasts.
- No server mixes the media. Without a trusted media relay, every member
  sends its media to each member that shows it, so such rooms suit small
  groups. Members that share a network can share the download too: join
  with `JoinOptions::default().with_site_forwarding(true)` and, for each
  remote member, one member per site downloads its media once and serves it
  to the others (see
  [site forwarding](../concepts/peer-groups.md#site-forwarding)).
- Members send room broadcasts only to media relays they attached as
  trusted for the room's root
  (`MediaRelayConfig::with_trusted_prefix(ticket.room_id().prefix())`), which
  fan them out to larger rooms. See
  [trusted media relays](../concepts/peer-groups.md#trusted-media-relays),
  and [Rooms](../reference/relay.md#rooms) for the tokens iroh-live-relay
  needs.
- If every member listed in a ticket is offline, joining succeeds, but the
  room stays empty until another member reaches this one.

## Chat

A room carries only broadcasts, so chat is one more broadcast.
`rooms::chat::Chat::new(&room)` publishes this member's chat as a broadcast
named `chat` and reads every other member's. `Chat::send` sends a message,
and `Chat::recv` returns the next one another member sent. `Chat::split`
parts it into a `Writer` and the `Messages`, for an application that sends
from one place and receives in another. The `chat` track holds a JSON window
of the last ten seconds of messages, the format `@moq/room` reads, and
`irl room` uses it for its chat panel.

## Where to go next

- [Watch a broadcast and render it](watch.md) draws each member's frames.
- [Make a one-to-one call](call.md) for two people.
