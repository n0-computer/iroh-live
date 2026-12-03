# Publish at your own path

This page publishes at a path of your own choosing, to a chosen set of peers.
`LivePaths` publishes at `live/<endpoint id>/<name>` to every granted
session. For anything else, use `Node::publish` and `Node::subscribe`
directly. [Paths, layouts and tickets](paths.md) explains the
idea.

## In short

```rust,no_run
# use iroh::EndpointId;
# use iroh_live::{Audience, Node, media::LocalBroadcast};
# fn run(node: &Node, other: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
// A path of your own, visible to `other` only.
let path = format!("stage/{}/main", node.id());
let publication = node.publish(&path, Audience::peers([other]))?;
let broadcast = LocalBroadcast::try_from(publication.broadcast().clone())?;
# drop((publication, broadcast));
# Ok(())
# }
```

## The program

`Node::publish(path, audience)` takes any path and any audience, and
`Node::subscribe(path, reach)` any path. `Audience::peers` limits who sees the
broadcast, and moq enforces it on each live session. Nothing here is a
ticket: the subscriber needs the publisher's id and the path.

The subscriber's node also has to let the publisher announce that path. The
live paths allow only `live/<endpoint id>/`, so this program adds a second
rule, `stage/<endpoint id>/`, and lets peers publish at both. Run
`stage publish <viewer endpoint id>` on one machine and `stage watch
<publisher endpoint id>` on the other. Each prints its own id on start.

```rust,no_run
use iroh::{EndpointId, protocol::Router};
use iroh_live::{
    Audience, EndpointConfig, Node, Reach,
    NodeConfig, PathOwnership,
    media::{LocalBroadcast, MediaSpec, PlayerConfig, SubscriptionExt},
    moq_net::{Prefix, Prefixes},
};

/// Puts a peer's broadcasts at `stage/<peer>/<name>`.
#[derive(Debug, Clone)]
struct Stage;

impl PathOwnership<EndpointId> for Stage {
    fn owned_paths(&self, peer: &EndpointId) -> Prefixes {
        let prefix: Prefix = format!("stage/{peer}").parse().expect("a valid prefix");
        Prefixes::from(prefix)
    }

    fn owner_of(&self, path: &str) -> Option<EndpointId> {
        let (peer, name) = path.strip_prefix("stage/")?.split_once('/')?;
        let id: EndpointId = peer.parse().ok()?;
        (id.to_string() == peer && !name.is_empty()).then_some(id)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let config = NodeConfig::default()
        .with_path_ownership(Stage)
        .with_publish_own_paths();
    let node = Node::new(endpoint.clone(), config);
    let router = node.mount(Router::builder(endpoint)).spawn();
    let me = node.id();
    println!("our id: {me}");

    let mut args = std::env::args().skip(1);
    let (mode, other) = (args.next(), args.next());
    let other: EndpointId = other
        .ok_or("usage: stage <publish|watch> <other id>")?
        .parse()?;
    match mode.as_deref() {
        Some("publish") => {
            // Visible to `other` only.
            let audience = Audience::peers([other]);
            let publication = node.publish(&format!("stage/{me}/main"), audience)?;
            let broadcast = LocalBroadcast::try_from(publication.broadcast().clone())?;
            broadcast.set_media(MediaSpec::test()).await?;
            tokio::signal::ctrl_c().await?;
        }
        _ => {
            let path = format!("stage/{other}/main");
            let subscription = node.subscribe(&path, Reach::Direct(other)).await?;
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

## Changing the audience

To change the set later, publish with `Audience::Peers(set)` and keep a clone
of the `n0_watcher::Watchable` set. A peer taken out of the set loses the
path at once. `Publication::set_audience` replaces the audience of a running
publication.

`Node::publish_with(path, audience, fill)` fills the broadcast before it is
announced, so a reader never sees it empty. With `LivePaths::path_for(id, name)`
it publishes under the live layout to another audience.

## Where to go next

- [Paths, layouts and tickets](paths.md) explains the `PathOwnership`
  trait.
- [Access control](../concepts/access.md#audience) explains the audiences.
