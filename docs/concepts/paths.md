# Paths and tickets

A *path* names a broadcast, such as `live/<endpoint id>/hello`. A *peer area*
is a prefix whose next segment is a peer's endpoint id, and that peer's
*spot* in it is the only place it may publish there. A *publication* is a
broadcast published at a path, and a *ticket* is a string that carries a path
and its publisher to a viewer.

## Why paths name their publisher

The path of a broadcast is the same on every link, direct or through a
media relay, so a node has to stop one peer from publishing at another peer's
path. iroh-live puts the publisher's endpoint id into the path, and lets each
peer publish only under its own id.

## Peer areas and spots

A *peer area* is declared as a pattern. `live/{peer}`, which every node
declares, makes `live/<id>` and every path beneath it the *spot* of the peer
`<id>`, and is an *ungrouped peer area*: one area that every peer shares. A
declaration may instead give each group its own peer area:
`rooms/{group}/{peer}`, which a node that runs rooms declares, makes every
`rooms/<room id>` a *group's peer area* with the spots
`rooms/<room id>/<endpoint id>`. A *reserved prefix* is a declared prefix in
which no peer has a spot. `PeerAreas` holds a node's declarations, and
`NodeConfig::with_peer_areas` sets them.

Inside a peer area a peer publishes only at its spot. The node reads each
publish prefix a peer holds against its peer areas:

- A prefix at a peer area's root, such as `live`, means "publish here as
  yourself", and keeps the holder's spot. A client without an endpoint id,
  such as a browser on a media relay, has no spot and keeps nothing there.
- A prefix inside the holder's spot stays as it is, and a prefix in another
  peer's spot keeps nothing.
- A prefix above a peer area, such as the empty prefix above `live`, is
  refused: the node refuses the session rather than guess what was meant.
- A prefix outside every peer area, such as `studio/main`, stays as it is,
  and the grant decides who publishes there.

Within that, a peer publishes into a node only what the policy grants and the
paths the node reads from it, its [claims](access.md#what-goes-into-nodeconfig).

## The home area

`Node::publish(name)` places `name` at the node's spot in its *home area*,
`live` unless `NodeConfig::with_home_area` sets another:
`live/<endpoint id>/<name>`. `Node::path_for(peer, name)`,
`Node::ticket_for(peer, name)` and the call service use the home area too, so
two peers that call each other need the same one.

```rust,no_run
# use iroh_live::{EndpointConfig, Node, NodeConfig, Publication, media::LocalBroadcast};
# async fn f() -> Result<(), Box<dyn std::error::Error>> {
# let endpoint = EndpointConfig::from_env()?.bind().await?;
let node = Node::new(endpoint, NodeConfig::default());
// live/<endpoint id>/hello, published while `publication` lives.
let publication: Publication<LocalBroadcast> = node.publish("hello").build()?;

// Every name of this node under fleet/ instead of live/. The node declares
// fleet/{peer} beside live/{peer}.
let fleet = NodeConfig::default().with_home_area("fleet".parse()?)?;
# drop((publication, fleet));
# Ok(())
# }
```

Each room runs on a [peer group](peer-groups.md) at `rooms/<room id>`, a
group's peer area, with paths `rooms/<room id>/<endpoint id>/<name>`. While
the room lives, only its members publish there, each at its spot, and with
site forwarding on, the site's ingress serves the remote members' spots
(see [Trust](peer-groups.md#trust)). A media relay that fans rooms out
keeps each member to the same spot, see
[Peer groups](peer-groups.md#trusted-media-relays).

## Placing a broadcast

`group.publish(name)` puts a name at `<root>/<endpoint id>/<name>` under a
[peer group](peer-groups.md)'s root for its members only, as `Room::publish`
does, and `node.publish_at(path)` publishes at exactly `path`. A name is one
segment, so `node.publish("live/studio")` fails with `Error::InvalidName`.
[Publish at your own path](../advanced/custom-paths.md) shows each form, and
peer areas of your own.

## Who sees it

By default every session whose grant covers the path sees the broadcast,
attached media relays included. `.audience(Audience::peers(peers))` shows it
to those peers only, and never to a media relay. `group.publish(name)` shows
it to a peer group's members and places the name under its root.
`Publication::set_audience` changes the set later, as calls do.
[Access control](access.md#audience) explains the audiences.

## The handle

`build`, `build_with` and `build_value` build the body before anyone can see
the broadcast and return a `Publication<B>`. The last clone of the handle to
drop unpublishes it, so `let _ = node.publish("cam").build::<B>()?` unpublishes
at once. `publication.broadcast()` returns the body, such as a
`LocalBroadcast` to fill.

## Grants and prefixes

A grant is a set of path prefixes. A prefix such as `stage/<id>` covers its
own path and every path beneath it, the empty prefix covers every path, and a
prefix holds no wildcard. Token claims from moq-auth are written as path
patterns instead, where `*` matches one segment and `**` the rest of the
path. iroh-live reads `foo/**` as the prefix `foo`, and refuses a claim with
any other wildcard, as [Use tokens](../advanced/tokens.md) explains.

## Broadcast tickets

A `BroadcastTicket` holds a publisher's endpoint id and the path of one of its
broadcasts. `Publication::ticket()` returns the ticket of a publication, and
`Node::ticket_for(peer, name)` the ticket of a peer's broadcast `name` in the
node's home area. `Node::subscribe_ticket` subscribes to it from any node,
whatever that node's policy, as long as the path lies in the publisher's spot
or outside the reader's peer areas.

```rust,no_run
# use iroh_live::{BroadcastTicket, Node};
# fn f(node: Node, peer: iroh::EndpointId) -> Result<(), Box<dyn std::error::Error>> {
let ticket = node.ticket_for(peer, "hello")?;
println!("{ticket}"); // ilv1:<endpoint id>/live/~/hello
let parsed: BroadcastTicket = ticket.to_string().parse()?;
# Ok(())
# }
```

A broadcast ticket is not a secret: the publisher's policy and the
publication's audience decide who may read it. The ticket holds no network
addresses, since iroh finds them from the endpoint id through DNS and
[pkarr](https://pkarr.org), or mDNS on a local network.

A *call ticket* is a broadcast ticket for the `call` path. `irl call` prints
one.

## Room tickets

A `RoomTicket` holds the room's secret, from which its gossip topic and its
public room id derive, and a list of *bootstrap members*, the members a new
member joins through. Its string is an `iroh_tickets` ticket of kind
`room3`, and a ticket of the earlier `room2` kind is refused.
`Room::ticket()` returns the room's ticket with this member listed, so share
that one with the people who join.

A room ticket is a bearer secret: anyone who has it can join the room and
read its broadcasts. Share it only with the people you invite.

## Where to go next

- [Access control](access.md) explains policies and what goes into `NodeConfig`.
- [Publish at your own path](../advanced/custom-paths.md) places broadcasts in peer areas of your own.
- [Calls and rooms](../guides/calls-and-rooms.md)
