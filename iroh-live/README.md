# iroh-live

Live audio and video over [iroh](https://github.com/n0-computer/iroh).

A `Node` publishes broadcasts at paths and subscribes to paths, over a direct
session with a peer or an attached media relay. `Node::publish(name)` puts a
broadcast at `live/<endpoint id>/<name>` and returns a `Publication`, which
keeps it published while it lives, and a `BroadcastTicket` names it for a
viewer. The crate re-exports the node as `iroh_live::node`, moq-net as
`iroh_live::moq_net`, the media crates as `iroh_live::media`, and the rooms
crate as `iroh_live::rooms`.

The crate still has git dependencies (`rcan` and moq), so it is not on
crates.io.
Depend on it through git:

```toml
iroh-live = { git = "https://github.com/n0-computer/iroh-live", features = ["full"] }
```

An app that only subscribes and decodes, such as a server that receives
streams, takes `player` instead, which builds no publisher (`publisher` is
the send side alone):

```toml
iroh-live = { git = "https://github.com/n0-computer/iroh-live", features = ["player"] }
```

## Example

Publish the camera and the microphone, and share the ticket:

```rust,no_run
# use iroh::protocol::Router;
# use iroh_live::{EndpointConfig, Node, NodeConfig, Publication};
# use iroh_live::media::{LocalBroadcast, MediaSpec};
# async fn publish() -> Result<(), Box<dyn std::error::Error>> {
let endpoint = EndpointConfig::from_env()?.bind().await?;
let node = Node::new(endpoint.clone(), NodeConfig::default());
// Accepts the viewers. Keep it: dropping it stops accepting.
let router = node.mount(Router::builder(endpoint)).spawn();
let publication: Publication<LocalBroadcast> = node.publish("hello").build()?;
let broadcast = publication.broadcast();
broadcast.set_media(MediaSpec::camera()).await?;
println!("{}", publication.ticket());
# Ok(())
# }
```

On the other side, subscribe and play:

```rust,no_run
use iroh_live::media::SubscriptionExt;
# use iroh_live::{BroadcastTicket, Node, media::PlayerConfig};
# async fn watch(node: Node, ticket: BroadcastTicket) -> Result<(), Box<dyn std::error::Error>> {

let subscription = node.subscribe_ticket(&ticket).await?;
let player = subscription.remote_broadcast().play(PlayerConfig::default())?;
let mut frames = player.video_frames();
# Ok(())
# }
```

The [Rust quickstart](../docs/getting-started/library-quickstart.md) has
both sides as complete programs, with their imports.

## Examples

- `examples/publish.rs` publishes a camera and a microphone, with a simulcast
  ladder behind `--simulcast`. Needs `capture`.
- `examples/publish-pi.rs` publishes a Raspberry Pi camera. Needs `rpicam`.
- `examples/moq_only.rs` serves a broadcast at a path outside the default
  convention, with `Node::publish_at`.
- `examples/contacts_only.rs` admits only a node's contacts, and drops one on
  `Node::reauthorize`.
- `examples/subscribe_test.rs` is the helper the browser test suite runs.

## More

- The [guides](../docs/SUMMARY.md) cover calls, rooms, custom paths,
  media relays, recording, access control and data tracks.
- [Cargo features](../docs/reference/features.md) lists this crate's
  features. `crypto-aws-lc-rs`, `rcan`, `mdns`, `portmapper` and `openh264`
  are on by default.
- The crate docs list the main types and which futures are cancellation safe.
