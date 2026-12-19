# Make a one-to-one call

A call is two broadcasts: each side publishes its own to the other peer only,
and plays the other's. [Calls and rooms](calls-and-rooms.md) explains the
convention.

## In short

```sh
irl call             # prints this side's ticket and waits
irl call <TICKET>    # on the other machine
```

```rust,no_run
# use iroh_live::{Node, calls::CallService, media::{LocalBroadcast, PlayerConfig, SubscriptionExt}};
# async fn run(node: &Node) -> Result<(), Box<dyn std::error::Error>> {
// A caller rings by publishing its side into the node, which the service
// lets each peer do while it runs. `calls.side()` is this side, which only
// the peer in a call reads.
let calls: CallService<LocalBroadcast> = CallService::new(node)?;
println!("call me: {}", calls.ticket());
let peer = calls.next_ring().await.ok_or("the call service ended")?;
let call = calls.answer(peer).await?;
let player = call.subscription().remote_broadcast().play(PlayerConfig::default())?;
# drop(player);
# Ok(())
# }
```

## With `irl`

```sh
irl call             # shows this side's ticket and QR code, and waits
irl call <TICKET>    # on the other machine
```

Scanning the other side's QR code from the waiting screen also places the
call. Every capture flag of `irl publish` applies to what this side sends.

## From Rust

`CallService::new` publishes this side at `live/<endpoint id>/call`, visible to
nobody until a call. A caller rings this node by publishing its side into
it, at the caller's spot. A node takes only what it reads from a peer, so
while the service runs, it reads that path over every session it has
(`SubscribeBuilder::over`). The read waits for the side, and ends with the
session. Dropping the service ends the reads, and no peer can ring the node
any more.
`CallService::call(peer)` rings the peer and waits until it answers, with no
time limit, so bound it with a timeout. Two peers that ring each other at once
get one `Call` on each side.

Run the program on one machine with no argument. It prints its ticket and
answers the first peer that rings. Run it on another machine with that
ticket, and it calls.

```rust,no_run
use std::time::Duration;

use iroh::protocol::Router;
use iroh_live::{
    BroadcastTicket, EndpointConfig, Node, NodeConfig,
    calls::CallService,
    media::{LocalBroadcast, MediaSpec, PlayerConfig, SubscriptionExt},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default());
    // The peer dials in to read our side.
    let router = node.mount(Router::builder(endpoint)).spawn();

    let calls: CallService<LocalBroadcast> = CallService::new(&node)?;
    calls.side().set_media(MediaSpec::test()).await?;

    let call = match std::env::args().nth(1) {
        Some(ticket) => {
            let peer = ticket.parse::<BroadcastTicket>()?.publisher();
            tokio::time::timeout(Duration::from_secs(60), calls.call(peer)).await??
        }
        None => {
            println!("call me: {}", calls.ticket());
            let peer = calls.next_ring().await.ok_or("the call service ended")?;
            calls.answer(peer).await?
        }
    };
    let player = call.subscription().remote_broadcast().play(PlayerConfig::default())?;
    let mut frames = player.video_frames();
    while let Some(frame) = frames.next().await {
        println!("peer frame {}", frame.size());
    }

    // Dropping the call hangs up too.
    call.hang_up();
    router.shutdown().await?;
    Ok(())
}
```

The program uses test sources. Swap in a camera and a microphone as in
[Publish a camera, screen or file](publish.md), or follow the
[call tutorial](call-app.md), which adds a window, the speaker and echo
cancellation.

## Answering

A peer rings while its side holds a ring for this node in the track
`rings/<this node's id>`, a new random number for every call, so a peer that
hangs up and calls again at once rings again. No listing names the track, but
any peer shown a side can ask for the track of an id it knows, and can tell
when that side's node rang that peer. Each value carries the time it was
written, so the reader learns when the node last rang, answered or gave up on
the peer, sees each later ring as it happens, and may learn when the earlier
ones started and ended, for as long as the peer has a call or a session with
the node.
`CallService::next_ring()` waits for the first peer that rings, as in the
program above, and `CallService::ringing()` watches every peer that rings now,
for a list to pick from. `CallService::answer(peer)` takes one of their calls.
`CallService::ticket()` names this side, as text or a QR code for the caller.

`Call::ended()` resolves with a `HangUpReason` that says why the call ended.
Dropping the `Call`, or `Call::hang_up`, takes this side's path away from the
peer, which ends the peer's read. The broadcast keeps running for the next
call.

Every peer the policy admits can ring the node while its call service runs.
A filter on the policy, such as a contact list, keeps strangers from ringing, see
[Control access](../advanced/control-access.md#contacts-only).

## Where to go next

- [Run a room](rooms.md) for more than two people.
- [Use iroh-live on Android](../advanced/android.md): the Android demo uses
  the same convention, so a phone can call `irl call`.
