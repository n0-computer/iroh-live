# Peer groups

A *peer group* is a member list on a group's
[peer area](paths.md#peer-areas-and-spots), such as `groups/party` in the
declaration `groups/{group}/{peer}`. Use it when your app
already knows who may see what, such as a meeting server that hands each
client the list of the others: each member then publishes for the members
only, and no member can publish in another member's name.

Peer groups are experimental, and the API may change. A peer group is not
a MoQ group, the run of frames in a track.

## Use a peer group

Each member's node declares the same per-group peer area, such as
`groups/{group}/{peer}`, and creates the peer group with the same root in
it, such as `groups/party`, and the same member list from
`PeerGroup::set_members`. `Node::peer_group` fails with `NotAGroupPeerArea`
for a root that is not a group's peer area. A member publishes at
`<root>/<its id>/<name>` with `group.publish(name)`, and only the members can
read it. That builder takes no other audience: `.audience(..)` with another
one makes `build` fail with `PeerGroupMismatch`. Keep the peer group alive as
long as its publications, since they reach nobody once its last handle
drops:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, NodeConfig, PeerArea, Publication, node::PeerGroup};

/// Returns the config of a node that runs peer groups under `groups/`.
fn config() -> Result<NodeConfig, Box<dyn std::error::Error>> {
    let groups = PeerArea::per_group("groups".parse()?);
    Ok(NodeConfig::default().with_peer_area(groups)?)
}

/// The peer group and this member's camera in it, kept together.
struct Party {
    group: PeerGroup,
    camera: Publication,
}

fn join(node: &Node, members: Vec<EndpointId>) -> Result<Party, Box<dyn std::error::Error>> {
    let group = node.peer_group("groups/party")?;
    group.set_members(members);
    // groups/party/<this node's id>/cam, to the members only.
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
relays to fan their media out. Attach one with
`MediaRelayConfig::iroh(relay).with_trusted_prefix(root)` only when it keeps
each publisher to its own spot under the root: it admits an announcement at
`<root>/<id>/...` only from `<id>`'s own authenticated session. The node
cannot check that, so it trusts the media relay and its operator with it,
under the prefixes it names and no others. `iroh-live-relay` does this for
rooms, see [its reference](../reference/relay.md#rooms).

A media relay trusted under a root:

- serves reads of the current members' paths under that root, with
  `Via::Any`, which takes the member's session or the media relay's,
  whichever serves first, and with `Via::Relays`. It never serves a path of
  a peer outside the group, and an untrusted media relay's route never
  answers there.
- is offered the node's publications in the peer groups under that root,
  even in `MediaRelayMode::PublishOnly`, and serves them to everyone it
  admits.

The media relay's peer areas limit who may publish as whom, not who reads.
Its operator has to keep subscribe grants for the root to the members, see
[the media relay's Rooms section](../reference/relay.md#rooms). Without a
trusted media relay, `Via::Any` reads directly and `Via::Relays` fails with
`NoRoute`.

## Who publishes under the root

Under the root the peer group decides alone what each peer may publish,
whatever the node's policy or a claim grants there: a member publishes under
`<root>/<its id>/`, and any other peer nothing. Once the peer group ends, the
policy decides again, each peer at its spot. A policy grant *above* the
group's peer area, such as `Grant::everything()` or the declaration's
prefix `groups`, is refused with the session.

A path that several members take turns at, such as a shared whiteboard,
lies beside the root, and the policy grants it: with
`Open(Grant::subscribe_only().with_publish_prefix("board")?)`, any admitted
peer may publish at `board`, and a read resolves whichever member
publishes it. Publish it to `Audience::peers(members)` to keep it among
the members. A media relay shares such a path through a token that grants
it outside the media relay's peer areas.

A peer group adds its members' paths to every session the policy admits.
To keep a member out, reject its session in the policy.

Each root and its publications stay with one peer group:

- A root is a group's peer area, `<prefix>/<group>` under a per-group
  declaration. `Node::peer_group` fails with `NotAGroupPeerArea` for any
  other root, such as `live`, `live/<id>` or the declaration's prefix
  itself.
- Every publication under the root uses the peer group's audience, and
  that audience fits only paths under the root. `Node::peer_group`, the
  publish builder and `Publication::set_audience` fail with
  `PeerGroupMismatch` otherwise.
- A root takes one peer group at a time. `Node::peer_group` fails with
  `RootOverlap` while one lives there, and with `PeerGroupMismatch`
  while a publication of an ended one is still alive under the root.

## Trust

A peer group rests on these assumptions:

- Members are trusted with each other's media.
- The member list is trusted. Each node trusts its own list, and nothing
  checks that two members hold the same one.
- Media relays see a peer group's media only when trusted for its root.
  Do not put a media relay's endpoint id in the member list, see
  [Access control](access.md#audience).

## How rooms use it

Each room runs on a peer group at `rooms/<room id>`, in the peer area
`rooms/{group}/{peer}` that a node with rooms declares, and sets the member
list from its gossip announcements. `Room::publish` publishes into that peer
group. Do not create a peer group of your own under `rooms`, since it fails
the room's joins with `RootOverlap`. See
[Run a room](../guides/rooms.md).
