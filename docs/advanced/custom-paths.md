# Publish at your own path

`Node::publish(name)` puts a broadcast at `live/<endpoint id>/<name>` and
shows it to every granted session. This page places broadcasts elsewhere: under
another root, with a path convention of your own, or at an exact path such as
a space that a token grants. [Paths and tickets](../concepts/paths.md) explains the idea.

## In short

```rust,no_run
# use iroh::EndpointId;
# use iroh_live::{Audience, LivePaths, Node, PathConvention, Publication, media::LocalBroadcast};
# fn run(node: &Node, other: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
// studio/a/<this node's id>/monitor, to every granted session.
let monitor: Publication<LocalBroadcast> = node
    .publish_at(LivePaths::with_root("studio/a".parse()?).path_for(node.id(), "monitor")?)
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
| `node.publish(name)` | the node's convention, `live/<id>/<name>` by default | most programs |
| `group.publish(name)` | `<root>/<id>/<name>` under the peer group's root | a [peer group](../concepts/peer-groups.md), for its members only |
| `node.publish_at(path)` | exactly `path` | a path that names no publisher, such as a token space, or one of another convention |

`publish(name)` takes one segment. A name that is empty or holds a `/` fails
with `Error::InvalidName`, so `node.publish("live/studio")` never lands at
`live/<id>/live/studio` by mistake.

## A convention of your own

`PathConvention` names a publisher's broadcast, and its `PathOwnership` half
is the node's ownership rule: it checks ticket claims, opens peers' own
paths, and cuts every grant inside its domain to the holder's own paths.

This program puts every peer's broadcasts at `stage/<endpoint id>/<name>`.
Run `stage publish <viewer endpoint id>` on one machine and `stage watch
<publisher endpoint id>` on the other. Each prints its own id on start.

```rust,no_run
use iroh::{EndpointId, protocol::Router};
use iroh_live::{
    Audience, EndpointConfig, Node, NodeConfig, PathConvention, PathOwnership, Publication, media::{LocalBroadcast, MediaSpec, PlayerConfig, SubscriptionExt},
    moq_net::{Path, Prefix, Prefixes},
};

/// Puts a peer's broadcasts at `stage/<peer>/<name>`.
#[derive(Debug, Clone)]
struct StagePaths;

impl PathConvention for StagePaths {
    fn path_for(&self, publisher: EndpointId, name: &str) -> Result<Path, iroh_live::node::Error> {
        Ok(format!("stage/{publisher}/{name}").try_into()?)
    }
}

impl PathOwnership<EndpointId> for StagePaths {
    fn domain(&self) -> Prefixes {
        Prefixes::from("stage".parse::<Prefix>().expect("a prefix"))
    }

    fn owned_paths(&self, peer: &EndpointId, within: &Prefixes) -> Prefixes {
        let prefix: Prefix = format!("stage/{peer}").parse().expect("a valid prefix");
        Prefixes::from(prefix).intersect(within)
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
    // publish(name), calls and ticket_for use stage/<id>/<name>, and peers may
    // publish into this node at their own stage paths.
    let config = NodeConfig::default()
        .with_paths(StagePaths)?
        .with_publish_own_paths();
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

To use the convention for one publication only, on a node that keeps
`live/` as its own, publish at its path:
`node.publish_at(StagePaths.path_for(node.id(), "cam")?)`.
Peers then publish into this node at `stage/` only if its ownership rule
covers `stage/` too: `with_paths((LivePaths::default(), StagePaths))` names
broadcasts with `LivePaths` and gives each peer its paths under both roots.

## A token space

A space that a token grants, such as `spaces/alice/bob/cam` in
[Use tokens](tokens.md), names an account and not this node's endpoint id.
No convention names it and no ownership rule applies, so publish at the path
itself:

```rust,no_run
# use iroh_live::{Node, Publication, media::LocalBroadcast};
# fn run(device: &Node) -> Result<(), Box<dyn std::error::Error>> {
let cam: Publication<LocalBroadcast> = device.publish_at("spaces/alice/bob/cam").build()?;
# drop(cam);
# Ok(())
# }
```

## Changing the audience

`.audience(Audience::peers(set))` fixes the set. To change it later, publish
with `.audience(Audience::Peers(set))` and keep a clone of the
`n0_watcher::Watchable` set. A peer taken out of the set loses the path at
once. `Publication::set_audience` replaces the audience of a running
publication.

`PublishBuilder::build_with(fill)` fills the broadcast before it is
announced, so a reader never sees it empty.

## Where to go next

- [Paths and tickets](../concepts/paths.md) explains conventions and ownership.
- [Access control](../concepts/access.md#audience) explains the audiences.
