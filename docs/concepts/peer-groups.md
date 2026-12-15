# Peer groups

A *peer group* is a member list on a path root. Use it when your app
already knows who may see what, such as a meeting server that hands each
client the list of the others: each member then publishes for the members
only, and no member can publish in another member's name.

Peer groups are experimental, and the API may change. A peer group is not
a MoQ group, the run of frames in a track.

## Use a peer group

Each member's node creates the peer group with the same root, such as
`party`, and the same member list from `PeerGroup::set_members`. A member
publishes at `<root>/<its id>/<name>` with `group.publish(name)`, and only
the members can read it. Keep the peer group alive as long as its
publications, since they reach nobody once its last handle drops:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, Publication, node::peer_group::PeerGroup};

/// The peer group and this member's camera in it, kept together.
struct Party {
    group: PeerGroup,
    camera: Publication,
}

fn join(node: &Node, members: Vec<EndpointId>) -> Result<Party, Box<dyn std::error::Error>> {
    let group = node.peer_group("party")?;
    group.set_members(members);
    // party/<this node's id>/cam, to the members only.
    let camera: Publication = group.publish("cam").build()?;
    Ok(Party { group, camera })
}
```

Members subscribe under the root as usual, and
`PeerGroup::path_for(member, name)` names a member's broadcast. Under the
root, `Node::subscribe` reads only over a session with the member the path
names, or with a trusted media relay (below), never through a route another
peer or another media relay announced. A read of this node's own path
resolves its own publication.

## Trusted media relays

A media relay's route proves nothing about who published it, so by default
a peer group's paths never come from one. Large peer groups still need media
relays to fan their media out. Attach such a relay with
`RelayConfig::iroh(relay).with_trusted_root(root)` when it keeps each
publisher to its own paths under the peer group's root too: it admits an announcement
at `<root>/<id>/...` only from `<id>`'s own authenticated session. The node
cannot check that, so it trusts the relay and its operator with it, under
the roots it names and no others.
`iroh-live-relay` keeps rooms this way: with a token for
`rooms/<room id>`, each member publishes there only at its own paths, as
long as no unidentified client may publish under `rooms/` (see
[its reference](../reference/relay.md#rooms)). A media relay trusted under
a root:

- serves reads of the current members' paths under that root over its
  session, with `Source::Any`, which takes the member's session or the
  relay's, whichever serves first, and with `Source::Relays`. A route an
  untrusted media relay brings to the same path never answers.
- is offered the node's publications in the peer groups under that root,
  even with `with_consume(false)`, and serves them to everyone it admits.

The relay's ownership clamp limits who may publish as whom, not who reads.
It serves the peer group's media to any client whose subscribe grant covers
the root, so its operator has to keep those grants to the members, see
[the media relay's Rooms section](../reference/relay.md#rooms).

Without such a relay, `Source::Any` reads directly and `Source::Relays`
fails with `NoRoute`.

Under the root the peer group decides alone what each peer may publish,
whatever the node's policy or a ticket claim grants there: a member
publishes under `<root>/<its id>/`, and any other peer nothing. The root is
part of the node's domain, so a policy grant *above* it, such as
`Grant::everything()`, keeps only the peer's own paths beneath it.

A path that several members take turns at, such as a shared whiteboard,
lies beside the root, and the policy grants it: with
`Open(Grant::subscribe_only().with_publish_prefix("board")?)`, any admitted
peer may publish at `board`, and a read resolves whichever member
publishes it. Publish it to `Audience::peers(members)` to keep it among
the members. A media relay shares a path the same way, through a
token that grants it outside the relay's `live/` and `rooms/`.

A peer group adds its members' paths to every session the policy admits.
To keep a member out, reject its session in the policy.

Each root and its publications stay with one peer group:

- A root may neither cover nor lie under another peer group's root or a
  root of the node's path convention, `live` by default. `Node::peer_group`
  fails with `RootOverlap` for `live`, for `live/<id>`, and for a root
  inside another peer group's. The empty root is no valid root.
- Every publication under the root uses the peer group's audience, and
  that audience fits only paths under the root. `Node::peer_group`, the
  publish builder and `Publication::set_audience` fail with
  `PeerGroupMismatch` otherwise.
- A root takes one peer group at a time. `Node::peer_group` fails with
  `PeerGroupExists` while one lives there, and with `PeerGroupMismatch`
  while a publication of an ended one is still alive under the root.

## Trust

A peer group rests on these assumptions:

- Members are trusted with each other's media.
- The member list is trusted. Each node trusts its own list, and nothing
  checks that two members hold the same one.
- Media relays see a peer group's media only when trusted under its root.
  Do not put a media relay's endpoint id in the member list, see
  [Access control](access.md#audience).

## How rooms use it

Each room runs on a peer group at `rooms/<room id>`, and sets the member
list from its gossip announcements. `Room::publish` publishes into that peer
group. Do not create a peer group of your own under `rooms`, since it fails
the room's joins with `RootOverlap` or `PeerGroupExists`. See
[Run a room](../guides/rooms.md).
