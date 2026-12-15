# Paths and tickets

A *path* names a broadcast, such as `live/<endpoint id>/hello`. A *path
convention* says where a publisher's broadcast `name` goes, and a *path
ownership* rule says which peer owns a path. A *publication* is a broadcast
published at a path, and a *ticket* is a string that carries a path and its
publisher to a viewer.

## Why paths name their publisher

The path of a broadcast is the same on every link, direct or through a
media relay, so a node has to stop one peer from publishing at another peer's
path. iroh-live puts the publisher's endpoint id into the path, and lets each
peer publish only under its own id.

## The node's convention

`Node::publish(name)` places `name` with the node's convention. That is
`LivePaths::default()`, which puts a broadcast at `live/<endpoint id>/<name>`,
unless `NodeConfig::with_paths` sets another. `Node::ticket_for(peer, name)`
and the call service follow it too, so two peers that call each other need the
same convention.

```rust,no_run
# use iroh_live::{EndpointConfig, LivePaths, Node, NodeConfig, Publication, media::LocalBroadcast};
# async fn f() -> Result<(), Box<dyn std::error::Error>> {
# let endpoint = EndpointConfig::from_env()?.bind().await?;
let node = Node::new(endpoint, NodeConfig::default());
// live/<endpoint id>/hello, published while `publication` lives.
let publication: Publication<LocalBroadcast> = node.publish("hello").build()?;

// Every broadcast of this node under fleet/ instead of live/.
let fleet = NodeConfig::default().with_paths(LivePaths::with_root("fleet".parse()?))?;
# drop((publication, fleet));
# Ok(())
# }
```

A convention is also an ownership rule: `LivePaths` says each peer owns the
paths under `live/<its id>`. Inside the convention's *domain*, `live` for
the live paths, a path belongs to the peer the rule names or to no one, so a
bare `live/<id>` is no one's. The node cuts every grant to that rule: inside
the domain a peer publishes only at its own paths, whatever the policy grants.
`NodeConfig::with_publish_own_paths()` lets each peer publish into the node at
those paths. A claim, which a ticket subscribe and a subscribe that may dial
the publisher take, succeeds only for a path the rule gives the peer, so a
path outside the domain is no one's to claim. To keep every peer
out of an area, pair the convention with a `Reserved` rule,
`with_paths((LivePaths::default(), Reserved("fleet".parse()?)))`.

Rooms need no rule here: each room runs on a [peer group](peer-groups.md) at
`rooms/<room id>`, with paths `rooms/<room id>/<endpoint id>/<name>`, and the
peer group lets each member publish at its own paths in the room. A media
relay that fans rooms out keeps each member to the same paths, see
[Peer groups](peer-groups.md#trusted-media-relays).

## Placing a broadcast

`group.publish(name)` puts a name at `<root>/<endpoint id>/<name>` under a
[peer group](peer-groups.md)'s root for its members only, as `Room::publish`
does, and `node.publish_at(path)` publishes at exactly `path`. A name is one
segment, so `node.publish("live/studio")` fails with `Error::InvalidName`.
[Publish at your own path](../advanced/custom-paths.md) shows each form, and a
convention of your own.

## Who sees it

By default every session whose grant covers the path sees the broadcast,
attached media relays included. `.to_peers(peers)` shows it to those peers
only, and never to a media relay. `.to_peer_group(&group)` shows it to a
peer group's members and places the name under its root. The audience
chosen last places the name. `.audience(Audience::Peers(set))` takes a set the
caller keeps changing, as calls and rooms do.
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
`Node::ticket_for(peer, name)` the ticket of a peer's broadcast `name` under
the node's convention. `Node::subscribe_ticket` subscribes to it from any
node on the same convention, whatever that node's policy.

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
- [Publish at your own path](../advanced/custom-paths.md) places broadcasts with a convention of your own.
- [Calls and rooms](../guides/calls-and-rooms.md)
