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
# use iroh_live::{Node, calls::Calls, media::{LocalBroadcast, PlayerConfig, SubscriptionExt}};
# async fn run(node: &Node) -> Result<(), Box<dyn std::error::Error>> {
// The node needs NodeConfig::with_publish_own_paths(): the peer publishes
// its side into it. `calls.side()` is this side, which only the peer in a
// call reads.
let calls: Calls<LocalBroadcast> = Calls::new(node)?;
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

`Calls::new` publishes this side at `live/<endpoint id>/call`, visible to
nobody, and keeps it published while the service lives. `calls.side()`
returns it. The peer publishes its side into this node, so the node needs
`NodeConfig::with_publish_own_paths()`. Without it, `call` and `answer` fail
with `calls::Error::NotGranted`, whose message names that setting. Both nodes
have to use the same path convention. `Calls::call(peer)` rings the peer and waits until it answers, with no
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
    calls::Calls,
    media::{LocalBroadcast, MediaSpec, PlayerConfig, SubscriptionExt},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default().with_publish_own_paths());
    // The peer dials in to read our side.
    let router = node.mount(Router::builder(endpoint)).spawn();

    let calls: Calls<LocalBroadcast> = Calls::new(&node)?;
    calls.side().set_media(MediaSpec::test()).await?;

    let call = match std::env::args().nth(1) {
        Some(ticket) => {
            let peer = ticket.parse::<BroadcastTicket>()?.peer();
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

A node learns that a peer rings when the peer's `call` path appears in its
route table. `Calls::next_ring()` waits for the first peer that rings, as in
the program above, and `Calls::ringing()` watches every peer that rings now,
for a list to pick from. `Calls::answer(peer)` takes one of their calls.
`Calls::ticket()` names this side, as text or a QR code for the caller.

`Call::ended()` resolves with a `HangUpReason` that says why the call ended.
Dropping the `Call`, or `Call::hang_up`, takes this side's path away from the
peer, which ends the peer's read. The broadcast keeps running for the next
call.

Each node's policy must let the other publish its `call` path, as
`NodeConfig::with_publish_own_paths()` does. A filter on its policy, such as
a contact list, keeps strangers from ringing, see
[Control access](../advanced/control-access.md#contacts-only).

## Where to go next

- [Run a room](rooms.md) for more than two people.
- [Use iroh-live on Android](../advanced/android.md): the Android demo uses
  the same convention, so a phone can call `irl call`.
