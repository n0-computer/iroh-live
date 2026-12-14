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
root, `Reach::Direct(member)` and `Reach::Both(member)` resolve the path
through a session with that member only, never through another peer's
route or a media relay's. `Reach::Relays` and a read that names this node
as the peer resolve only this node's own publication there.

Under the root the peer group decides alone what each peer may publish,
whatever the node's policy or a ticket claim grants there: a member
publishes under `<root>/<its id>/`, and any other peer nothing. A policy
grant *above* the root, such as `Grant::everything()` or one over `rooms`
for a root under `rooms`, still reaches beneath it, because a grant is a set
of prefixes and cannot leave a subtree out. Such a grant lets a peer route
another member's path into `Node::origin`. A read pinned to that member
never resolves the route, but waits while it lasts. Give peers grants beside
the root, not above it, if members must not be able to pose as each other.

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
- Media relays never see peer group media. Do not put a media relay's
  endpoint id in the member list, see [Access control](access.md#audience).

## How rooms use it

Each room runs on a peer group at `rooms/<room id>`, and sets the member
list from its gossip announcements. `Room::publish` publishes into that peer
group. Do not create a peer group of your own under `rooms`, since it fails
the room's joins with `RootOverlap` or `PeerGroupExists`. See
[Run a room](../guides/rooms.md).
