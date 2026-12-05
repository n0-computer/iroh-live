# Paths and tickets

A *path* names a broadcast, such as `live/<endpoint id>/hello`. A *path
convention* says where a publisher's broadcast `name` goes, and a *path
ownership* rule says which peer owns a path. A *publication* is a broadcast
published at a path, and a *ticket* is a string that carries a path and its
publisher to a viewer.

## Why paths name their publisher

The path of a broadcast is the same on every link, direct or through a
media relay. A node therefore has to stop one peer from publishing at another
peer's path. Otherwise a viewer could read the wrong stream. iroh-live puts
the publisher's endpoint id into the path, and lets each peer publish only
under its own id.

## The node's convention

`Node::publish(name)` places `name` with the node's convention. That is
`LivePaths::default()`, which puts a broadcast at `live/<endpoint id>/<name>`,
unless `NodeConfig::with_paths` sets another. `Node::ticket_for(peer, name)`
and the call service follow the same convention, so two peers that call each
other use the same one.

```rust,no_run
# use iroh_live::{EndpointConfig, LivePaths, Node, NodeConfig, Publication, media::LocalBroadcast};
# async fn f() -> Result<(), Box<dyn std::error::Error>> {
# let endpoint = EndpointConfig::from_env()?.bind().await?;
let node = Node::new(endpoint, NodeConfig::default());
// live/<endpoint id>/hello, published while `publication` lives.
let publication: Publication<LocalBroadcast> = node.publish("hello").build()?;

// Every broadcast of this node under fleet/ instead of live/.
let fleet = NodeConfig::default().with_paths(LivePaths::with_root("fleet".parse()?));
# drop((publication, fleet));
# Ok(())
# }
```

A convention is also an ownership rule: `LivePaths` says each peer owns the
paths under `live/<its id>`. The node checks ticket claims with that rule, and
`NodeConfig::with_publish_own_paths()` lets each peer publish into the node at
the paths it owns. Rooms add `RoomPaths::all()`, with paths
`rooms/<endpoint id>/<topic>/<name>`, through `with_path_ownership`. A node
that runs rooms takes
`NodeConfig::default().with_path_ownership(RoomPaths::all()).with_publish_own_paths()`,
which `RoomsNode` sets up. Inside the *domain* of the convention or a rule,
such as `live`, a path belongs to the peer the rule names or to no one, so a
bare `live/<id>` is no one's. Only a path outside every domain falls back to
the generic rule: it is a peer's when exactly one segment is its endpoint
id.

## Placing a broadcast

The builder that `publish` returns places a broadcast in one of four ways:

- `node.publish(name)` uses the node's convention.
- `.paths(convention)` puts it where another convention says, such as
  `LivePaths::with_root(root)` for `<root>/<endpoint id>/<name>`,
  `RoomPaths::in_room(topic)`, or one of your own.
- `.to_peer_group(&group)` puts it at `<root>/<endpoint id>/<name>` under a
  [peer group](peer-groups.md)'s root, for its members only.
- `node.publish_at(path)` publishes at exactly `path`, such as a space that
  a token grants.

A name is one segment. `node.publish("live/studio")` fails with
`Error::InvalidName` rather than landing at `live/<id>/live/studio`.
[Publish at your own path](../advanced/custom-paths.md) shows each form, and a
convention of your own.

## Who sees it

By default every session whose grant covers the path sees the broadcast,
attached media relays included. `.to_peers(peers)` shows it to those peers
only, and never to a media relay. `.to_peer_group(&group)` shows it to a
peer group's members. `.audience(Audience::Peers(set))` takes a set the
caller keeps changing, as calls and rooms do.
[Access control](access.md#audience) explains the audiences.

## The handle

A terminal of the builder, `build`, `build_with` or `build_value`, builds the
body before anyone can see the broadcast and returns a `Publication<B>`. The
broadcast stays published while any clone of the handle lives. The last clone
to drop unpublishes it. `let _ = node.publish("cam").build::<B>()?` therefore
unpublishes at once, so bind the handle to a name. `publication.broadcast()`
returns the body, such as a `LocalBroadcast` to fill. A service that follows a
publication without keeping it holds `publication.downgrade()`.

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
node, whatever that node's policy.

```rust,no_run
# use iroh_live::{BroadcastTicket, Node};
# fn f(node: Node, peer: iroh::EndpointId) -> Result<(), Box<dyn std::error::Error>> {
let ticket = node.ticket_for(peer, "hello")?;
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
from that media relay and does not dial the publisher:

```rust,no_run
# use iroh_live::{Publication, Token, media::LocalBroadcast};
# fn f(publication: Publication<LocalBroadcast>, relay: iroh::EndpointId, viewer_token: Token)
# -> Result<(), iroh_live::node::Error> {
let ticket = publication.ticket().with_relay(relay).with_token(viewer_token)?;
println!("{ticket}");
# Ok(())
# }
```

Only a publication with the default audience reaches a media relay. See
[Tokens in a ticket](../advanced/tokens.md#tokens-in-a-ticket).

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

- [Access control](access.md) explains policies and what goes into `NodeConfig`.
- [Publish at your own path](../advanced/custom-paths.md) places broadcasts with a convention of your own.
- [Calls and rooms](../guides/calls-and-rooms.md)
