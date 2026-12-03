# Paths, layouts and tickets

A *path* names a broadcast, such as `live/<endpoint id>/hello`. A *layout* is
the rule that says where each peer publishes, and which peer owns a path. A
*ticket* is a string that carries a path, and its publisher, to a viewer.

## Why paths name their publisher

The path of a broadcast is the same on every link, direct or through a
media relay. A node therefore has to stop one peer from publishing at another
peer's path. Otherwise a viewer could read the wrong stream. iroh-live puts
the publisher's endpoint id into the path, and lets each peer publish only
under its own id.

## `LivePaths`

`LivePaths` is the convention iroh-live ships, and the one a node uses unless
`NodeConfig::with_paths` sets another. It puts a peer's broadcasts at
`live/<endpoint id>/<name>`, and as an ownership rule says each peer owns
the paths under its id. `NodeConfig::with_publish_own_paths` lets each peer
publish there, and `LivePaths::publish`, `path_for` and `ticket_for` build on
the same rule:

```rust,no_run
# use iroh_live::{EndpointConfig, LivePaths, Node, NodeConfig, media::LocalBroadcast};
# async fn f() -> Result<(), Box<dyn std::error::Error>> {
# let endpoint = EndpointConfig::from_env()?.bind().await?;
let live_paths = LivePaths::default();
let node = Node::new(endpoint, NodeConfig::default());
let broadcast: LocalBroadcast = live_paths.publish(&node, "hello")?; // live/<endpoint id>/hello
# Ok(())
# }
```

Rooms use a second convention, `RoomPaths`, with paths
`rooms/<endpoint id>/<topic>/<name>`. A node that runs both adds it:
`NodeConfig::default().with_path_ownership(RoomPaths::all()).with_publish_own_paths()`.

## Your own paths

The node itself takes any path. `Node::publish(path, audience)` and
`Node::subscribe(path, reach)` apply no layout. A layout of your own
implements the [`PathOwnership`](https://iroh.live/api/moq_ext_access/trait.PathOwnership.html) trait: `owned_paths` returns the
prefixes a peer may publish under, and `owner_of` returns the peer that owns a
path. The two must agree: the owner of any path in `owned_paths(peer)` is `peer` or
no one. Ownership must also carry down: every path beneath one that a peer
owns is owned by that peer or by no one. A grant covers a whole subtree, so a
peer allowed to publish at its own path may publish beneath it too. Keep the
owner in a leading segment, as `live/<peer>/...` does, not a trailing one.
The agreement matters for [ticket claims](../concepts/access.md).
[Publish at your own path](custom-paths.md) is a complete program.

A grant is a set of path prefixes. A prefix such as `stage/<id>` covers its
own path and every path beneath it, the empty prefix covers every path, and a
prefix holds no wildcard. Token claims from moq-auth are written as path
patterns instead, where `*` matches one segment and `**` the rest of the
path. iroh-live reads `foo/**` as the prefix `foo`, and refuses a claim with
any other wildcard, as [Use tokens](tokens.md) explains.

## Broadcast tickets

A `BroadcastTicket` holds a publisher's endpoint id and the path of one of its
broadcasts. `LivePaths::ticket(id, name)` builds the ticket for
`live/<id>/<name>`, and `Publication::ticket()` returns the ticket of any
publication. `Node::subscribe_ticket` subscribes to it from any node, whatever
that node's policy.

```rust,no_run
# use iroh_live::{BroadcastTicket, Node, LivePaths};
# fn f(node: Node, live_paths: LivePaths) -> Result<(), Box<dyn std::error::Error>> {
let ticket = live_paths.ticket_for(node.id(), "hello")?;
println!("{ticket}"); // irl:advey...
let parsed: BroadcastTicket = ticket.to_string().parse()?;
# Ok(())
# }
```

A broadcast ticket without a token is not a secret. It names a publisher and
a path, and the publisher's policy and the publication's audience decide who
may read it. A ticket with a token is a secret, since anyone who has it can
present the token.

The ticket holds no network addresses. iroh finds them from the endpoint id:
through DNS and [pkarr](https://pkarr.org) (signed records published to a
DHT) on the internet, and through mDNS on a local network. That also keeps
the QR code small.

The string is `irl:` and the base32 of a binary payload whose first
field names the kind of ticket, broadcast or room, and the version of
its fields. A newer iroh-live may write a kind or version an older one
cannot read, which then fails with "this ticket needs a newer iroh-live,
please upgrade". A token rides in its shortest form: an rcan chain in its
binary form, and a JWT as its text. `Ticket` parses either kind. Parsing
accepts either case, and `to_qr_string()` returns the uppercase form,
which a QR code holds in fewer modules.

A ticket may also name a media relay, with `with_relay`, and a token for the
viewer to present there, with `with_token`. A viewer then reads the broadcast
from that media relay and does not dial the publisher. See
[Tokens in a ticket](tokens.md#tokens-in-a-ticket).

A *call ticket* is a broadcast ticket for the `call` path. `irl call` prints
one.

## Room tickets

A `RoomTicket` holds a gossip topic and a list of *bootstrap members*, the
members a new member joins through. Its string is a ticket of the room kind,
in the same `irl:` form as a broadcast ticket. Tickets of earlier versions,
`ilv1:` and `room2`, are refused with a request for a new ticket.
`Room::ticket()` returns the room's ticket with this member listed, so share
that one with the people who join.

A room ticket is a bearer secret: anyone who has it can join the room and
read its broadcasts. Share it only with the people you invite.

## Where to go next

- [Access control](../concepts/access.md) explains how a layout becomes a policy.
- [Calls and rooms](../guides/calls-and-rooms.md)
