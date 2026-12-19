# Send data without media

A broadcast is a set of tracks, and a track is a stream of groups of frames.
Nothing requires them to be video, so a node can carry control messages,
telemetry or application state over the same sessions, routes and access
control as its media.

## In short

```rust,no_run
# use iroh_live::Node;
# fn run(node: &Node) -> Result<(), Box<dyn std::error::Error>> {
// A latest-value JSON track. A late reader gets the newest value at once.
let publication = node.publish("control").build_value::<u64>("latency")?;
publication.broadcast().update(&120)?;
# drop(publication);
# Ok(())
# }
```

## A control channel

This program publishes a broadcast with one track that ticks every second.
Run it with no argument to serve, and with the printed id to read. It needs no
media feature.

```rust,no_run
use std::time::Duration;

use iroh::{EndpointId, protocol::Router};
use iroh_live::{
    EndpointConfig, Node, NodeConfig, Publication, moq_net::{Timescale, Timestamp, frame::Frame, clock::Instant, track},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default());
    let router = node.mount(Router::builder(endpoint)).spawn();

    match std::env::args().nth(1) {
        None => {
            let me = node.id();
            println!("read with: {me}");
            let publication: Publication = node.publish("control").build()?;
            let mut control = publication
                .broadcast()
                .create_track(
                    "control",
                    track::Info::default().with_timescale(Timescale::MILLI),
                )
                .ok_or("the track exists")?;
            for n in 0u32.. {
                let now = Timestamp::from(Instant::now());
                control.write_frame(Frame::new(now, format!("tick {n}").into_bytes()))?;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        Some(id) => {
            let peer: EndpointId = id.parse()?;
            let subscription = node.subscribe(node.path_for(peer, "control")?).await?;
            let mut control = subscription
                .broadcast()
                .track("control")?
                .subscribe(None)
                .await?
                .ordered();
            while let Some(item) = control.next_item().await? {
                let mut group = match item {
                    track::Item::Group(group) => group,
                    track::Item::Gap { range, .. } => {
                        println!("skipped groups {range:?}");
                        continue;
                    }
                    _ => continue,
                };
                while let Some(frame) = group.read_frame().await? {
                    println!("{}", String::from_utf8_lossy(&frame.payload));
                }
            }
        }
    }
    router.shutdown().await?;
    Ok(())
}
```

Frames are bytes, so the format is yours. `ordered()` delivers groups in
sequence, and a reader that falls behind still skips to the newest group and
reports the groups it gave up on as a gap. Put a self-contained message in
each group when a reader should never wait for old ones.

## Latest-value state

Some state needs only its newest value, such as a setting or a status.
`PublishBuilder::build_value` publishes a latest-value JSON track of any
`serde` type, and `Subscription::value_track` reads it. `latest()` skips to
the newest value, and a late reader gets the current one at once. The reader
follows the subscription, so it reads on after the publisher restarts.

The writer stamps each update with the time it is made, in milliseconds, and
`update_at` takes a time of your choice. A reader sees the stamp as the
value's `at`. A copy that came over moq-lite-06 or older loses the stamp, and
its `at` only orders the values, so put a time in the value itself when every
reader needs one. Clones of the writer share the track, and the last one to
drop finishes it:

```rust,no_run
use iroh_live::{Node, Publication, Subscription, ValueReader, ValueWriter};

fn publish_latency(node: &Node) -> Result<Publication<ValueWriter<u64>>, Box<dyn std::error::Error>> {
    let publication = node.publish("control").build_value::<u64>("latency")?;
    publication.broadcast().update(&150)?;
    publication.broadcast().update(&120)?;
    // Published while the returned handle lives. Its last clone to drop
    // unpublishes the broadcast and finishes the track.
    Ok(publication)
}

async fn read_latency(subscription: &Subscription) -> Result<(), Box<dyn std::error::Error>> {
    let mut latency: ValueReader<u64> = subscription.value_track("latency")?;
    while let Some(timed) = latency.latest().await? {
        println!("latency {} ms", timed.value);
    }
    Ok(())
}
```

Both fail with a `ValueError`, which wraps the moq-json error and converts
with `?` into an `n0_error::Result`.

To put value tracks next to others, create them in the fill closure of
`PublishBuilder::build_with`, so they exist before a reader can ask for them.
`ValueWriter::new(broadcast, name)` adds one to any broadcast, and
`LocalBroadcast::value_track` adds one next to the video and audio.
`ValueWriter::with_opts` takes a `ValueOpts`, which sets the track's
priority, compression and refresh, and the snapshot codec options. With
`with_deltas(false)`, each update starts a group of its own, so a new value
never waits behind a lost packet. `ValueWriter::from_track` wraps a timed
track made elsewhere, and `iroh_live::json` re-exports moq-json for other
typed JSON tracks. In a room, `room.publish(name)?.build_value(track)`
publishes a value track to the members, and `Room::member_values` reads it
from each of them, as [Rooms](../guides/rooms.md) describes.

## Without the media crates

The media crates are conveniences over `Node`. A program with no media can
depend on `iroh-live-node` alone, which `iroh_live::node` re-exports, and gets
the same node with the same sessions, route table and relay links.

### Read a broadcast without media

This reader needs no policy: a read that names its publisher with `.from`
lets the publisher publish that path while the read lives (see
[Access control](../concepts/access.md#what-goes-into-nodeconfig)). The
publishing side is
[`iroh-live/examples/moq_only.rs`](../../iroh-live/examples/moq_only.rs),
which serves `demo/hello`:

```sh
cargo run -p iroh-live --example moq_only     # prints its endpoint id
```

```rust,no_run
use iroh::EndpointId;
use iroh_live::node::{MoqPreset, Node, NodeConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let publisher: EndpointId = std::env::args()
        .nth(1)
        .ok_or("usage: reader <endpoint id>")?
        .parse()?;
    let endpoint = iroh::Endpoint::bind(MoqPreset).await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default());
    // Mount your own protocols on the same router.
    let router = node.mount(iroh::protocol::Router::builder(endpoint)).spawn();

    let subscription = node
        .subscribe("demo/hello")
        .from(publisher)
        .await?;
    println!("subscribed to {}", subscription.path());
    if let Some(link) = subscription.serving_link() {
        println!(
            "served by a {:?} link, rtt {:?}",
            link.kind, link.sample.rtt
        );
    }

    // Shuts down the node and closes the endpoint.
    router.shutdown().await?;
    Ok(())
}
```

`serving_link()` returns the link that serves the subscription now, with a
`NetworkSample` of its round trip, its loss, and the rates at which bytes
arrive and leave. `subscription.session()` returns the direct session that
serves it now. Ask the subscription each time instead of keeping the session
from the dial, since the subscription follows the publisher to another link.

### The rest of the node

- `Node::sessions()` watches the open sessions. `Session::network_paths()`
  lists the network paths to the peer, and `Session::connection()` is the
  iroh connection itself.
- `Session::sample()` returns the session's latest `NetworkSample`, and
  `Session::moq()` is the moq-net session itself.
- `Node::accepted()` streams the sessions the node accepts.
- A `policy::Queue` lets the application admit each peer itself, see
  [Control access](control-access.md#ask-the-user).

## Where to go next

- [The node and its transport](../internals/transport.md) explains the
  node in depth.
- [Broadcasts, tracks and renditions](broadcasts.md)
