# Nodes, sessions and routes

An iroh *endpoint* is a QUIC socket with a key pair. Its public key is the
*endpoint id*, which identifies the node to every peer. A `Node` is the
iroh-live state on top of one endpoint: its route table, its publications, its
sessions and its policy.

## Identity

The QUIC handshake proves that a peer holds the key of its endpoint id. A
node therefore always knows who is on the other side, and access control
starts from that id. Tickets and paths name publishers by endpoint id, so a
new key means new tickets.

`EndpointConfig::from_env()` reads the key from `IROH_SECRET`, as
[Environment variables and files](../reference/cli.md#environment-variables) describes.
Without it, `EndpointConfig::default()` makes a new key on every start. To
keep a key in a file, pass `iroh_live::load_or_create_secret_key(path)` as
`EndpointConfig::with_secret_key`.

## Binding the endpoint

`EndpointConfig::bind()` binds an endpoint with `MoqPreset`: iroh's default
iroh relays and address lookup, with BBR3 congestion control and the crypto
provider the `crypto-*` features pick (see
[Crates and features](../reference/features.md#crypto-backend)). BBR3 estimates
the path's bandwidth, which the player uses to pick a rendition (see
[Adaptive rendition switching](../internals/adaptive.md#signals)).
With the `mdns` feature, on by default, `EndpointConfig` also turns on mDNS,
so peers on one network find each other without internet access.
`EndpointConfig::with_mdns` changes that: `Mdns::Lookup` resolves peers
without announcing this node, and `Mdns::Off` turns mDNS off.
To set other iroh options, `EndpointConfig::apply(builder)` adds the same
settings to your own `iroh::endpoint::Builder`. Make your own settings after
`apply`.

## Mounting the node

`Node::new(endpoint, config)` creates the node. It does not accept
connections on its own. `Node::mount` adds its protocols to an iroh
`RouterBuilder` that the application owns, and the application can add other
protocols to the same router.

```rust,no_run
# use iroh::protocol::Router;
# use iroh_live::{EndpointConfig, Node, NodeConfig};
# async fn f() -> Result<(), Box<dyn std::error::Error>> {
# let endpoint = EndpointConfig::from_env()?.bind().await?;
let node = Node::new(endpoint.clone(), NodeConfig::default());
let router = node.mount(Router::builder(endpoint)).spawn();
# Ok(())
# }
```

A node that only watches does not need a router, since it only dials. A node
that publishes needs a router or a relay link. Without either, nobody can
reach it, and the node logs a warning when it publishes.

## Sessions

A *session* is a MoQ connection with one peer, which is another node or a
media relay. A node opens a session when it dials a peer, or accepts one when a
peer dials it. Each session carries the peer's announcements into the node's
*route table*, within what the node's [policy](../concepts/access.md) lets that peer
publish, clamped to the peer's own paths inside the node's ownership rule.
In the other direction, the session offers the peer the node's own
publications that the peer may see.

A session that `Node::connect` opens to a media relay is such a session:
the media relay announces over it only what the policy lets a peer publish,
and no other publisher's paths inside the node's domain. To read what a
media relay forwards, attach it as a relay link (below).

A node never forwards. It offers a peer only its own publications, never a
route it learned from another link.

## Routes and relay links

A *route* is a way to reach a broadcast: a session or a relay link that
announces its path. The node keeps every route it learns in its route table,
and a subscription reads from the best route there.

A *relay link* is a session with a media relay that the node keeps open.
`Node::attach_relay(RelayConfig::iroh(relay_id))` creates one, and it redials
with backoff when the session drops. A node attaches to media relays over
iroh only, such as `iroh-live-relay`. The media relay's routes enter
the same table at a higher cost than a direct session, so a direct route wins
while it exists.

- The media relay sees every publication with the `Granted` audience, and
  never a `Peers` one. A media relay that *pulls* a broadcast dials the
  publisher as an ordinary peer, though, so never put a media relay's
  endpoint id in a `Peers` set.
- By default the media relay's routes join the node's route table, so the
  node can subscribe to broadcasts on it. A node that only publishes sets
  `RelayConfig::with_consume(false)`.
- A relay link presents tokens on every dial, from `RelayConfig::tokens`.
  An `iroh://` link reports `RelayStatus::Refused` when the media relay
  refuses them, and keeps redialing.

[iroh relays and media relays](../concepts/relays.md) explains iroh relays and media relays.

## Reach

`Node::subscribe(path, reach)` looks the path up in the route table. If no
route is there yet, `Reach` says where to look:

| `Reach` | Effect |
|---|---|
| `Reach::Direct(id)` | Dial the publisher `id` |
| `Reach::Relays` | Wait for an attached media relay to announce the path |
| `Reach::Both(id)` | Dial `id`, and also take a media relay's route |

`Node::subscribe_ticket` uses the ticket's publisher and dials it.

## Switching routes

A subscription follows its path, not one route. One announcement of a
broadcast by its publisher is an *instance*, which can reach the node over
several routes. When the serving route goes, the subscription moves to
another route of the same instance, for example from a media relay to a direct
session, and does not end. When the publisher restarts the broadcast, the
subscription moves to the new instance.

A subscription ends only when no route serves the path. The node asks the
route table again 100 ms after a route goes, and the player gives up after
three seconds without one (see [Subscribing](../internals/subscribe.md)).

`Subscription::serving_link()` returns the link that serves a subscription
now, with its round trip and loss. The *serving link* is also what the player
measures to pick a rendition.

## Shutting down

Whoever binds the endpoint closes it. `Router::shutdown` shuts down the node
and every protocol mounted on the router, then closes the endpoint.
`Node::shutdown` ends the node's sessions and relay links, and leaves the
endpoint open. A node without a router calls `Node::shutdown` and then
`Endpoint::close`.

Most types clean up when dropped. Dropping the last clone of a broadcast
unpublishes it, and dropping a player stops its decoders.

## Where to go next

- [Rust quickstart](../getting-started/library-quickstart.md) has
  complete programs.
- [Send data without media](data.md#without-the-media-crates) shows
  `serving_link` in a program.
- [The node and its transport](../internals/transport.md) covers the route
  table, costs and announcements in depth.
