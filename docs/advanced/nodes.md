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
publish and the paths the node reads from it, cut to the peer's spots in the
node's [peer areas](../concepts/paths.md#peer-areas-and-spots).
In the other direction, the session offers the peer the node's own
publications that the peer may see.

A session that `Node::connect` opens to a media relay is such a session:
the media relay announces over it only what the policy lets a peer publish,
and no other publisher's spot in the node's peer areas. To read what a
media relay forwards, attach it as a relay link (below).

A node never forwards. It offers a peer only its own publications, never a
route it learned from another link.

## Routes and relay links

A *route* is a way to reach a broadcast: a session or a relay link that
announces its path. The node keeps every route it learns in its route table,
and a subscription reads from the best route there.

A *relay link* is a session with a media relay that the node keeps open.
`Node::attach_relay(MediaRelayConfig::iroh(relay_id))` creates one, and it redials
with backoff when the session drops. A node attaches to media relays over
iroh only, such as `iroh-live-relay`. The media relay's routes enter
the same table at a higher cost than a direct session, so a direct route wins
while it exists.

- The media relay sees every `Granted` publication and never a `Peers` one.
  It sees peer group publications only when trusted for their root, see
  [Peer groups](../concepts/peer-groups.md#trusted-media-relays). A media
  relay that *pulls* a broadcast dials the publisher as an ordinary peer, so
  never put a media relay's endpoint id in a `Peers` set.
- The media relay's routes join the route table, except in an ungrouped peer
  area or a reserved prefix that the node does not trust it for.
  `MediaRelayConfig::with_mode` picks `MediaRelayMode::PublishOnly` for a node
  that only publishes, or `ReadOnly` for one that offers the media relay
  nothing.
- A relay link presents the tokens `MediaRelayConfig::with_token` adds on
  every dial. An `iroh://` link reports `MediaRelayStatus::Refused` when the
  media relay refuses them, and keeps redialing.

See [iroh relays and media relays](../concepts/relays.md) for the difference
between the two.

## Reading and `Via`

`Node::subscribe(path)` returns a `SubscribeBuilder`, and awaiting it
resolves the path. The read's *publisher* is the peer whose spot holds the
path, such as `<peer>` in `live/<peer>/cam`. Outside every peer area,
`.from(id)` names it, and in a spot `.from(other)` fails with
`PublisherMismatch`. A ticket reads like `.from` the ticket's publisher.

A read with a publisher takes the publisher's own sessions and the media
relays the node trusts for the path: `live` by default, and the prefixes
`MediaRelayConfig::with_trusted_prefix` names. Where a peer group has site
forwarding on, a read of a member's spot also takes the site's ingress for
that member, which can alter what it serves, see
[Trust](../concepts/peer-groups.md#trust). It never takes an untrusted
media relay. Only `Via::Direct` proves who published the broadcast. Over a
media relay, the media relay vouches for it: iroh-live-relay keeps each
client to its spots, and a plain moq-relay does not. `.via(..)` picks the
carriers:

| `Via` | Effect |
|---|---|
| `Via::Any` (default) | In a spot of an ungrouped peer area, such as `live/<peer>/cam`, and without a publisher, follows the route table (below). Otherwise, for `.from` and ticket reads outside the peer areas and every read in a group's peer area, reads over the publisher's session or a trusted media relay's, whichever serves first, and with site forwarding on tries the site's ingress for the publisher before both |
| `Via::Direct` | Only the publisher's own sessions with this node |
| `Via::Relays` | Never dials the publisher, and claims nothing. Reads over a media relay trusted for the path, or, for a read without a publisher, any attached media relay outside groups' peer areas and the ungrouped peer areas and reserved prefixes it is not trusted for |

`.over(session)` reads over one session that the application holds, and
never dials. The session's peer is the publisher, as with `Via::Direct`. The
read waits on that session until the peer serves the path, and fails with
`NotAnnounced` if the session ends first. A call service reads each peer's
call side this way, which is how callers ring.

A read with a publisher, `Via::Relays` aside, *claims* its path, in the publisher's spot or
outside every peer area, so reading `node.path_for(peer, ..)` works on a
default node. The claim lasts as long as the subscription, and holds while
the read waits for the publisher to announce the path.

A read over sessions ends once no session it may take serves the path, or
once the publisher may no longer publish it here, such as when its grant
narrows. `.redial()` makes the node dial the publisher once when that
happens. The subscription then ends only if that dial fails, or the new
session does not serve the path within two seconds. A route table read
redials the same way when no route serves the path, at most once every 30
seconds. `.redial()` fails with `CannotRedial` on a read that never dials:
one with `Via::Relays`, one without a publisher, one `.over(session)`, and
one of this node's own path.

## Switching routes

A read that follows the route table follows its path, not one route. One
announcement of a broadcast by its publisher is an *instance*, which can
reach the node over several routes. When the serving route goes, the
subscription moves to another route of the same instance, for example from
a media relay to a direct session, and does not end. When the publisher
restarts the broadcast, the subscription moves to the new instance.

Such a subscription ends only when no route serves the path. The node asks
the route table again 100 ms after a route goes, and a player of the
subscription's `remote_broadcast()` ends with it. A read over sessions ends
as [Reading and `Via`](#reading-and-via) describes.

`Subscription::serving_link()` returns the link that serves a subscription
now, with its round trip and loss. The player measures this *serving link*
to pick a rendition.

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
