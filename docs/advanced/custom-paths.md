# Publish at your own path

`Node::publish(name)` puts a broadcast at `live/<endpoint id>/<name>` and
shows it to every granted session. This page places broadcasts elsewhere: in
another home area, in a peer area of your own, or at an exact path such as a
space that a token grants. [Paths and tickets](../concepts/paths.md) explains
the idea.

## In short

```rust,no_run
# use iroh::EndpointId;
# use iroh_live::{Audience, Node, PeerArea, Publication, media::LocalBroadcast};
# fn run(node: &Node, other: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
// studio/a/<this node's id>/monitor, to every granted session.
let studio: PeerArea = "studio/a/{peer}".parse()?;
let monitor: Publication<LocalBroadcast> = node
    .publish_at(studio.path_for(node.id(), "monitor")?)
    .build()?;
// Exactly this path, visible to `other` only.
let shared: Publication<LocalBroadcast> = node
    .publish_at("spaces/alice/bob/cam")
    .audience(Audience::peers([other]))
    .build()?;
# drop((monitor, shared));
# Ok(())
# }
```

## Three ways to place a broadcast

| Form | Path | For |
|---|---|---|
| `node.publish(name)` | the node's spot in its home area, `live/<id>/<name>` by default | most programs |
| `group.publish(name)` | `<root>/<id>/<name>` under the peer group's root | a [peer group](../concepts/peer-groups.md), for its members only |
| `node.publish_at(path)` | exactly `path` | a path that names no publisher, such as a token space, or a spot in another peer area |

`publish(name)` takes one segment. A name that is empty or holds a `/` fails
with `Error::InvalidName`, so `node.publish("live/studio")` never lands at
`live/<id>/live/studio` by mistake.

## Peer areas of your own

`NodeConfig::with_peer_areas` declares the node's peer areas, and
`NodeConfig::with_home_area` moves the home area, where `publish(name)`,
`path_for`, `ticket_for` and calls place names. Inside each declared area a
peer publishes into this node only at its spot, whatever the policy grants,
and a policy grant above an area, such as the empty prefix, is refused.
Declarations may not overlap, and the home area is always declared.

```rust,no_run
# use iroh_live::{NodeConfig, PeerAreas};
# fn run() -> Result<(), Box<dyn std::error::Error>> {
// live/{peer}, a per-member studio area, and a prefix no peer publishes in.
let areas = PeerAreas::default()
    .with_area("studio/a/{peer}".parse()?)?
    .with_reserved("admin".parse()?)?;
let config = NodeConfig::default().with_peer_areas(areas)?;
# drop(config);
# Ok(())
# }
```

This program puts every peer's broadcasts at `stage/<endpoint id>/<name>`.
Run `stage publish <viewer endpoint id>` on one machine and `stage watch
<publisher endpoint id>` on the other. Each prints its own id on start.

```rust,no_run
use iroh::{EndpointId, protocol::Router};
use iroh_live::{
    Audience, EndpointConfig, Node, NodeConfig, Publication,
    media::{LocalBroadcast, MediaSpec, PlayerConfig, SubscriptionExt},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    // publish(name), calls and ticket_for use stage/<id>/<name>, and peers
    // may publish into this node at their own spots under stage/.
    let config = NodeConfig::default().with_home_area("stage".parse()?)?;
    let node = Node::new(endpoint.clone(), config);
    let router = node.mount(Router::builder(endpoint)).spawn();
    println!("our id: {}", node.id());

    let mut args = std::env::args().skip(1);
    let (mode, other) = (args.next(), args.next());
    let other: EndpointId = other
        .ok_or("usage: stage <publish|watch> <other id>")?
        .parse()?;
    match mode.as_deref() {
        Some("publish") => {
            // stage/<our id>/main, visible to `other` only.
            let main: Publication<LocalBroadcast> =
                node.publish("main").audience(Audience::peers([other])).build()?;
            main.broadcast().set_media(MediaSpec::test()).await?;
            tokio::signal::ctrl_c().await?;
        }
        _ => {
            let subscription = node.subscribe(node.path_for(other, "main")?).await?;
            let player = subscription.remote_broadcast().play(PlayerConfig::default())?;
            let mut frames = player.video_frames();
            while let Some(frame) = frames.next().await {
                println!("frame {}", frame.size());
            }
        }
    }
    router.shutdown().await?;
    Ok(())
}
```

A third node that dials the publisher cannot resolve the path, since the
audience leaves it out.

To place one publication in another area, on a node that keeps `live` as its
home, publish at its path:
`node.publish_at(PeerArea::new("stage".parse()?).path_for(node.id(), "cam")?)`.
A reader that declares `stage/{peer}` too keeps other peers out of that spot;
one that does not reads `stage/...` as a path outside its peer areas, where
its grant and its reads decide who may publish.

A node that reads a peer area through a media relay trusts the relay for it
with `MediaRelayConfig::with_trusted_prefix`, and the relay has to declare the
same area: for iroh-live-relay, `--peer-area stage/{peer}`. A relay is trusted
for `live` by default.

## A token space

A space that a token grants, such as `spaces/alice/bob/cam` in
[Use tokens](tokens.md), names an account and not this node's endpoint id.
It lies outside every peer area, so the grant alone decides who publishes
there. Publish at the path itself:

```rust,no_run
# use iroh_live::{Node, Publication, media::LocalBroadcast};
# fn run(device: &Node) -> Result<(), Box<dyn std::error::Error>> {
let cam: Publication<LocalBroadcast> = device.publish_at("spaces/alice/bob/cam").build()?;
# drop(cam);
# Ok(())
# }
```

## Changing the audience

`.audience(Audience::peers(set))` sets the audience when publishing, and
`Publication::set_audience` replaces it on a running publication. A peer
taken out of the set loses the path at once.

`PublishBuilder::build_with(fill)` fills the broadcast before it is
announced, so a reader never sees it empty.

## Where to go next

- [Paths and tickets](../concepts/paths.md) explains peer areas and spots.
- [Access control](../concepts/access.md#audience) explains the audiences.
