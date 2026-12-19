# Publish through a media relay

A publisher with more viewers than its uplink serves, or with browser
viewers, pushes its broadcasts once to a media relay over a relay link, and
viewers read them from the media relay.
[iroh relays and media relays](../concepts/relays.md) explains when this helps.

## In short

```sh
irl publish --relay <RELAY_ENDPOINT_ID>
```

```rust,no_run
# use iroh::EndpointId;
# use iroh_live::{MediaRelayConfig, MediaRelayMode, Node, Publication, media::LocalBroadcast};
# fn run(node: &Node, relay: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
// Pushes the node's publications to the media relay, and redials when it drops.
let link = node.attach_relay(MediaRelayConfig::iroh(relay).with_mode(MediaRelayMode::PublishOnly))?;
let publication: Publication<LocalBroadcast> = node.publish("pattern").build()?;
# drop((link, publication));
# Ok(())
# }
```

## With `irl`

```sh
irl publish --relay <RELAY_ENDPOINT_ID>
```

The media relay prints its endpoint id on start. `irl publish` stays attached
and redials if the session drops. It prints the path of the broadcast on the
media relay, `live/<publisher id>/<name>`. With `--no-serve` it accepts no
direct viewers and prints no ticket.

A media relay that only browsers read needs no push: it can pull a broadcast
by its ticket, see [Watch in a browser](browsers.md).

## From Rust

`Node::attach_relay` returns a `MediaRelayLink`. Every publication with the
`Granted` audience, the default of `Node::publish`, is then visible to the
media relay. One limited with `.audience(Audience::peers(..))` never is. A publisher that does
not need the media relay's other routes sets `MediaRelayMode::PublishOnly`.

A stock `iroh-live-relay` declares the peer areas `live/{peer}` and
`rooms/{group}/{peer}`, so it accepts a client's pushes there at its spot
only: `live/<id>/...`, and `rooms/<room id>/<id>/...` in a room its token
names. Room broadcasts go only to a media relay attached as trusted, see
[Rooms](../reference/relay.md#rooms) in its reference. A node with another
home area, set with `NodeConfig::with_home_area`, pushes its named
broadcasts there only where a token or a public prefix of the media relay
grants their paths, or where the relay declares that area too with
`--peer-area`.

```rust,no_run
use iroh::{EndpointId, protocol::Router};
use iroh_live::{
    EndpointConfig, MediaRelayConfig, MediaRelayMode, Node, NodeConfig, Publication,
    media::{LocalBroadcast, MediaSpec},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let relay: EndpointId = std::env::args()
        .nth(1)
        .ok_or("usage: relay <relay id>")?
        .parse()?;
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default());
    // Direct viewers still dial in. A relay-only publisher can skip the router
    // and close the endpoint itself.
    let router = node.mount(Router::builder(endpoint)).spawn();

    let link = node.attach_relay(MediaRelayConfig::iroh(relay).with_mode(MediaRelayMode::PublishOnly))?;

    let publication: Publication<LocalBroadcast> = node.publish("pattern").build()?;
    publication.broadcast().set_media(MediaSpec::test()).await?;
    println!("{}", publication.ticket());

    tokio::signal::ctrl_c().await?;
    link.detach().await;
    router.shutdown().await?;
    Ok(())
}
```

`MediaRelayLink::status()` watches whether the link is connected, and reports
`MediaRelayStatus::Refused` when the media relay refuses its token. A private
media relay, started with `--auth-key` or `--rcan-principal`, needs a token,
a JWT or an rcan chain, which the link presents through
`MediaRelayConfig::with_token`. With `irl publish --relay`, pass it with
`--relay-token-file`. See [Use tokens](../advanced/tokens.md#tokens-for-a-relay-link).

## Reading from a media relay

A viewer with a media relay attached with the default config reaches a
broadcast on it with `Via::Relays`, or with the default `Via::Any` to
also try a direct session with the publisher the path names:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, Via, MediaRelayConfig, Subscription, node::MediaRelayLink};

async fn read_via_relay(
    node: &Node,
    relay: EndpointId,
    path: &str,
) -> Result<(MediaRelayLink, Subscription), Box<dyn std::error::Error>> {
    // Stays attached until `detach` or the node shuts down.
    let link = node.attach_relay(MediaRelayConfig::iroh(relay))?;
    let subscription = node.subscribe(path).via(Via::Relays).await?;
    Ok((link, subscription))
}
```

This is how a Rust node reads a broadcast that a browser published on the
media relay, as `iroh-live/examples/subscribe_test.rs` does. `irl watch`
cannot, since a ticket names an iroh publisher, and a browser has no
endpoint id.

## Where to go next

- [Run a media relay](run-relay.md)
- [Watch in a browser](browsers.md)
