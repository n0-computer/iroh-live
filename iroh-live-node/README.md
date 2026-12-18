# iroh-live-node

The iroh-live node: [Media over QUIC](https://moq.dev/) over
[iroh](https://github.com/n0-computer/iroh) with one route table fed by direct
sessions and media relays.

A `Node` publishes broadcasts at paths and subscribes to paths. It keeps
one route table fed by every link it has: direct sessions with peers, and moq
media relays it is attached to. A path resolves to its cheapest route. When that
route dies, moq moves to another route of the same instance without ending the
subscription, and `Subscription::closed` asks the table again for any other.
`Node::subscribe(path)` returns a builder that dials the path's owner, and
its `Via` says which routes may serve the path: the publisher's sessions and
trusted media relays, only the publisher's own sessions (`Via::Direct`), or
only media relays (`Via::Relays`).
`Node::publish(name)` returns a builder, and the `Publication` it builds stays
published while any clone of it lives. `build_value` publishes a latest-value
JSON track that `Subscription::value_track` reads, and its `ValueWriter`
stamps each update. The node names a broadcast at its spot in its home peer
area, `live/<id>/<name>` unless `NodeConfig::with_home_area` sets another,
and `Node::publish_at` takes any path. Nothing here knows about media: a
broadcast holds whatever tracks you write. `EndpointConfig` binds an endpoint
with `MoqPreset`, a secret key and, with the default `mdns` feature, mDNS.

Use it for peer-to-peer MoQ with many sessions, media relays, admission and per-peer
visibility. For a single plain MoQ session without a route table, use
[`moq-transport-iroh`](../moq-transport-iroh), which this crate is built on.
For media, use
[`iroh-live`](../iroh-live), which re-exports this crate as `iroh_live::node`.

```rust,no_run
use iroh_live_node::{MoqPreset, Node, NodeConfig, Publication};

# async fn run(peer: iroh::EndpointId) -> Result<(), Box<dyn std::error::Error>> {
let endpoint = iroh::Endpoint::bind(MoqPreset).await?;
let node = Node::new(endpoint.clone(), NodeConfig::default());

// Accept sessions on every MoQ version this build speaks.
let router = node.mount(iroh::protocol::Router::builder(endpoint)).spawn();

// Publish a broadcast this process writes at live/<this node's id>/my-stream,
// to every granted session. It is created in the route table, peers read it
// without a copy, and it stays published while `publication` lives.
let publication: Publication = node.publish("my-stream").build()?;
let track = publication.broadcast().create_track("video", None).ok_or("the track exists")?;

// Resolve a peer's broadcast, dialing the peer the path names if no route
// exists yet.
let subscription = node.subscribe(node.path_for(peer, "camera")?).await?;
let consumer = subscription.broadcast();
# Ok(())
# }
```

## Who sees what

A publication's `Audience` says who sees it: `Granted`, a watched set of
`Peers`, or the members of a peer group, a member list on a group's peer
area (`Node::peer_group`). A session's `Grant` says what the peer may subscribe to and publish,
as moq-auth's path prefixes. `Audience` and `Grant` come from
[`moq-ext-access`](../moq-ext-access). The node's policy
(`NodeConfig::with_policy`) gives each peer its grant, and without one a peer
may read anything and publish nothing. The node then cuts every grant to its
peer areas (`NodeConfig::with_peer_areas`): inside a peer area, `live/{peer}`
by default, a peer publishes only at its spot, `live/<endpoint id>/...`, so
no peer can stand in for another, and a grant above a peer area is refused.
Beyond its grant, a peer publishes only the paths the node reads from it, for
as long as it reads, so two nodes on the default config read each other.

moq enforces it on each live session: the node authorizes every session, dialed
or accepted, for exactly the publications whose audience includes its peer, and
authorizes it again whenever a publication or an audience changes. A peer taken
out of an audience loses the path at once, and what it read there ends with
`Unauthorized`. Every link serves only the node's own publications, never a
route the node learned from another peer or a media relay.

The policy decides each session when it opens, in either direction, and
again when its grant expires and on `Node::reauthorize`. A new
decision replaces the session's grant, and a rejection closes it.
`policy::Open`, `Closed`, `from_fn` and `filter` compose policies:

```rust
use iroh_live_node::{Grant, NodeConfig, policy};

// A node on a trusted network: every peer reads anything, and publishes at
// its spot in live/, and anywhere under studio/.
let grant = Grant::subscribe_only()
    .with_publish_prefix("live")?
    .with_publish_prefix("studio")?;
let config = NodeConfig::default().with_policy(policy::Open(grant));
# Ok::<(), Box<dyn std::error::Error>>(())
```

To decide in the application, set a `policy::Queue` as the node's policy. Each
request waits in the queue until the application admits or rejects the
`Pending` that `Queue::next` yields. The node gives up on a decision after
the timeout `NodeConfig::with_decide_timeout` sets, 10 seconds by default, so
raise it when a person answers. `policy::Verify` lets a token decide, with JWT and rcan verifiers
behind features.

[Access control](../docs/concepts/access.md) covers the policies, tokens and the
trust model.

## Media relays

`Node::attach_relay(MediaRelayConfig::new(url))` stays attached to a media relay at
an `iroh://` URL, and redials it with backoff. A node attaches to media relays
over iroh only. The link runs moq-net's connect policy (`moq_net::Reconnect`),
which also follows a media relay's GOAWAY. `MediaRelayConfig::iroh(id)` builds the
`iroh://` URL from an endpoint id. `MediaRelayConfig::with_token` adds a token the
link presents on every dial, and `MediaRelayLink::tokens()` replaces them on a live
link. Publications with the `Granted` audience go to the media relay, and the
media relay's routes join the route table at a higher cost than a direct
route. A node that only publishes through the media relay sets
`MediaRelayMode::PublishOnly`.

A media relay is trusted for `live` by default, and for the prefixes
`MediaRelayConfig::with_trusted_prefix` names. On a media relay where anyone
may publish anywhere, a peer can publish `live/<victim>/cam`, so trust only
media relays that keep each publisher to its own spot, as `iroh-live-relay`
does. An untrusted media relay's announcements in an ungrouped peer area
never enter the route table, and a read with a publisher never takes one. A
reader that trusts no media relay subscribes with `Via::Direct`. Under a peer
group's root every read goes over a member's session or that of a media relay
trusted for that root, and only such a media relay sees the peer group's
publications.

## Links

Every link runs a connection monitor. `Subscription::serving_link()` returns a
`ServingLink` for whichever link serves the subscription, with the link's id,
kind and latest `NetworkSample`: round trip, minimum round trip, loss,
throughput, send rate and the peer's delivery estimate, with `None` for what is not
measured yet. `Subscription::session()` returns the direct session that
serves the subscription now, and `Session::sample()` reads a session's link
directly. `Session::moq()` gives the moq-net session itself, with its raw
statistics. `Node::accepted()` yields each accepted session once.
`NetworkSample` comes from `moq-ext-adaptive`, `ValueWriter` from
`moq-ext-json`, and `ALPN` and `HANDSHAKE_TIMEOUT` from `moq-transport-iroh`. This crate re-exports them.
`MoqPreset` is iroh's N0 preset with BBR3 congestion control, so the send-rate
estimate moq-net gives subscribers tracks the link. `Congestion` names BBR3,
CUBIC and NewReno, for a dial that compares controllers through
`ConnectOpts::with_quic`.

The `crypto-aws-lc-rs` (default), `crypto-ring` and `crypto-rind` features
pick the rustls crypto provider that iroh and moq's transports share.
`crypto_provider()` installs it as rustls's process default and returns it,
and `MoqPreset`, `MinimalPreset` and `EndpointConfig` hand it to iroh. With
more than one feature on, aws-lc-rs wins over ring, and both over rind, so
`crypto-ring` and `crypto-rind` need default features off. aws-lc-rs and
ring offer post-quantum key exchange first. With none on, the node runs on the
provider the application installs, and binding an endpoint fails without
one.

## Examples

`examples/delegated_publisher.rs` lets a device publish into another
account's space on an rcan capability chain. Run it with
`cargo run -p iroh-live-node --example delegated_publisher`.

## Features

`jwt` and `rcan` add the token verifiers to `policy`, and `rcan` is on by
default. `mdns`, on by default, adds `Mdns` and `EndpointConfig::with_mdns`
and the mDNS lookup `EndpointConfig` sets up; without it, peers on a network
without internet access do not find each other. `portmapper`, on by default,
asks the local router for port mappings over UPnP, PCP and NAT-PMP; without
it, a connection relies on hole punching and iroh relays. `qlog` writes a
qlog trace of every connection into the directory `QLOGDIR` names.
[Cargo features](../docs/reference/features.md) lists them, and says how
much disk the traces take.
