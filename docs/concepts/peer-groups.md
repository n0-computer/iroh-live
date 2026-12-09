# Peer groups

A *peer group* is a member list on a path root. Use it when your app
already knows who may see what, such as a meeting server that hands each
client the list of the others: each member then publishes for the members
only, and no member can publish in another member's name.

Peer groups are experimental, and the API may change. A peer group is not
a MoQ group, the run of frames in a track.

Each member's node creates the peer group with the same root, such as
`party`, and the application supplies the members with
`PeerGroup::set_members`. The node trusts that list as given. A member
publishes at `<root>/<its id>/<name>`, and only the members can read it.

## Use a peer group

Each member creates the peer group with the same root and the same member
list, and publishes into it with `.to_peer_group(&group)`:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, Publication, node::peer_group::PeerGroupOptions};

fn join(node: &Node, members: Vec<EndpointId>) -> Result<Publication, Box<dyn std::error::Error>> {
    let group = node.peer_group("party", PeerGroupOptions::default())?;
    group.set_members(members);
    // party/<this node's id>/cam, to the members only.
    let camera: Publication = node.publish("cam").to_peer_group(&group).build()?;
    Ok(camera)
}
```

Members subscribe under the root as usual, and
`PeerGroup::path_for(member, name)` names a member's broadcast. Under the
root, `Reach::Direct(member)` and `Reach::Both(member)` resolve the path
through a session with that member only, never through another peer's
route or a media relay's. `Reach::Relays` and a read that names this node
as the peer resolve only this node's own publication there.

Under the root the peer group decides alone what each peer may publish,
whatever the node's policy grants there: a member publishes under
`<root>/<its id>/`, and any other peer nothing, so no member can announce
a path in another member's name. A ticket claim adds nothing there
either. `PeerGroupOptions::with_open_paths` lets every member publish
anywhere under the root. A policy grant *above* the
root, such as `Grant::everything()` or one over `rooms` for a root under
`rooms`, still reaches beneath it, because a grant is a set of prefixes
and cannot leave a subtree out. Such a grant lets a peer route another
member's path into `Node::origin`; a read pinned to that member, with
`Reach::Direct(member)`, `Reach::Both(member)` or the member's session,
never resolves the route, but waits while it lasts. Give peers grants beside the root, not above it, if members must
not be able to pose as each other.

A peer group adds its members' paths to every session the policy admits.
To keep a member out, reject its session in the policy.

The peer group ends when its last handle drops, and its publications then
reach nobody, so keep the handle alive as long as the publications. These
rules apply:

- Peer group roots may not overlap. `Node::peer_group` fails with
  `PeerGroupOverlap` for a root that covers or lies under another peer
  group's root.
- A root may not overlap the node's own path convention, `live/<id>/` by
  default, and may not be empty. `Node::peer_group` fails with
  `ReservedPath` for `live`, for `live/<id>`, and for the empty root.
- Every publication under the root uses the peer group's audience, and
  that audience fits only paths under the root. `Node::peer_group`, the
  publish builder and `Publication::set_audience` fail with
  `NotPeerGroupAudience` otherwise.
- A root takes one peer group at a time. `Node::peer_group` fails with
  `PeerGroupExists` while one lives there, and with `NotPeerGroupAudience`
  while a publication of an ended one is still alive under the root.

## Trust

A peer group rests on these assumptions:

- Members are trusted with each other's media.
- The member list is trusted. Each node trusts its own list, and nothing
  checks that two members hold the same one.
- Media relays never see peer group media, and an iroh-live media relay
  pulls as a forwarder, which a publisher on this version never offers it
  either. Do not put a media relay's endpoint id in the member list: a
  relay that dials a member as an ordinary peer, or reaches an older
  publisher, would read the peer group's publications and serve them to
  everyone it admits.

## How rooms use it

A room is a place people join with a ticket. It finds its members, shows
who is there, and carries chat and shared values. A peer group is the
lower layer under it: each room runs on a peer group at `rooms/<room id>`,
and the room sets the member list from its gossip announcements.
`Room::publish` publishes into that peer group. Do not create a peer group
of your own under `rooms`: one that covers `rooms` or lies under a room's
root fails that room's joins with `PeerGroupOverlap`, and one at a room's
root fails them with `PeerGroupExists`. While a room is joined, its root
is taken. See [Run a room](../guides/rooms.md).
