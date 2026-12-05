# Publish through a media relay

A publisher that viewers cannot reach directly pushes its broadcasts to a
media relay over a relay link, and viewers read them from the media relay.
[iroh relays and media relays](../concepts/relays.md) explains when this helps.

## In short

```sh
irl publish --relay <RELAY_ENDPOINT_ID>
```

```rust,no_run
# use iroh::EndpointId;
# use iroh_live::{Node, Publication, RelayConfig, media::LocalBroadcast};
# fn run(node: &Node, relay: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
// Pushes the node's publications to the media relay, and redials when it drops.
let link = node.attach_relay(RelayConfig::iroh(relay).with_consume(false))?;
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
media relay, `live/<publisher id>/<name>`. Its ticket names
the media relay, so `irl watch <TICKET>` reads the broadcast there and does
not dial the publisher. With `--no-serve` it accepts no direct viewers.

On a private media relay, viewers need a token too. `--viewer-token-file`
puts one in the ticket, next to the publisher's own `--relay-token-file`:

```sh
irl publish --relay <RELAY_ENDPOINT_ID> --relay-token-file publisher.jwt \
  --viewer-token-file viewer.jwt
```

Anyone with the ticket can use its token, so give it a short lifetime and
only the right to read the broadcast's path. See
[Tokens in a ticket](../advanced/tokens.md#tokens-in-a-ticket).

A media relay that only browsers read needs no push: it can pull a broadcast
by its ticket, see [Watch in a browser](browsers.md).

## From Rust

`Node::attach_relay` returns a `RelayLink`. Every publication with the
`Granted` audience, the default of `Node::publish`, is then visible to the
media relay. One limited with `.to_peers(..)` never is. A publisher that does
not need the media relay's other routes sets `with_consume(false)`.

A stock `iroh-live-relay` accepts a client's pushes at its own paths only,
`live/<id>/...`. Room broadcasts never go to a media relay. A node on another convention, set with
`NodeConfig::with_paths`, pushes its named broadcasts there only where a
token or a public prefix of the media relay grants their paths.

```rust,no_run
use iroh::{EndpointId, protocol::Router};
use iroh_live::{
    EndpointConfig, Node, NodeConfig, Publication, RelayConfig,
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

    let link = node.attach_relay(RelayConfig::iroh(relay).with_consume(false))?;

    let publication: Publication<LocalBroadcast> = node.publish("pattern").build()?;
    publication.broadcast().set_media(MediaSpec::test()).await?;
    // Viewers of this ticket watch through the media relay.
    println!("{}", publication.ticket().with_relay(relay));

    tokio::signal::ctrl_c().await?;
    link.detach().await;
    router.shutdown().await?;
    Ok(())
}
```

`RelayLink::status()` watches whether the link is connected, and reports
`RelayStatus::Refused` when the media relay refuses its token. A private
media relay, started with `--auth-key` or `--rcan-principal`, needs a token,
a JWT or an rcan chain, which the link presents through
`RelayConfig::with_token`. With `irl publish --relay`, pass it with
`--relay-token-file`. See [Use tokens](../advanced/tokens.md#tokens-for-a-relay-link).

## Reading from a media relay

A viewer with a media relay attached with the default config reaches a
broadcast on it with `Reach::Relays`, or with `Reach::Both(publisher)` to
also try a direct session:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, Reach, RelayConfig, Subscription, node::RelayLink};

async fn read_via_relay(
    node: &Node,
    relay: EndpointId,
    path: &str,
) -> Result<(RelayLink, Subscription), Box<dyn std::error::Error>> {
    // Stays attached until `detach` or the node shuts down.
    let link = node.attach_relay(RelayConfig::iroh(relay))?;
    let subscription = node.subscribe(path, Reach::Relays).await?;
    Ok((link, subscription))
}
```

This is how a Rust node reads a broadcast that a browser published on the
media relay, as `iroh-live/examples/subscribe_test.rs` does. `irl watch`
cannot, since a ticket names an iroh publisher, and a browser has no
endpoint id. A broadcast from an iroh publisher has a ticket, and
`BroadcastTicket::with_relay` makes `Node::subscribe_ticket` read it from
the media relay.

## Where to go next

- [Run a media relay](run-relay.md)
- [Watch in a browser](browsers.md)
