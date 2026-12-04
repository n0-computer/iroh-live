# Peer groups

A *peer group* is a member list on a path root, with optional per-site
forwarding. Use it when your app already knows who may see what, such as a
meeting server that hands each client the list of the others: each member
then publishes for the members only, and no member can publish in another
member's name.

Peer groups are experimental. The API and the wire format of the hints may
change without notice. A peer group is not
a MoQ group, the run of frames in a track.

Each member's node creates the peer group with the same root, such as
`party`, and the application supplies the members with
`PeerGroup::set_members`. The node trusts that list as given. A member
publishes at `<root>/<its id>/<name>`, and only the members can read it.
With forwarding on, members behind one network egress form a *site*. One
member of the site pulls each remote broadcast once over the uplink and
serves it to the others over the LAN.

## Use a peer group

Each member creates the peer group with the same root and the same member
list, and publishes into it with `.to_peer_group(&group)`:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, Publication, node::peer_group::PeerGroupOptions};

fn join(node: &Node, members: Vec<EndpointId>) -> Result<Publication, Box<dyn std::error::Error>> {
    let group = node.peer_group("party", PeerGroupOptions::default().with_forwarding(true))?;
    group.set_members(members);
    // party/<this node's id>/cam, to the members only.
    let camera: Publication = node.publish("cam").to_peer_group(&group).build()?;
    Ok(camera)
}
```

Members subscribe under the root as usual, and
`PeerGroup::path_for(member, name)` names a member's broadcast. With
forwarding on, a remote broadcast arrives through the member of the site
that pulls it, and through the member's own route when that member goes
away. `PeerGroup::forwarding_plan` watches which paths this node pulls for
its site, and which members share the site.

Each member may read everything under the root and publish under
`<root>/<its id>/`, so no member can announce a path in another member's
name. `PeerGroupOptions::with_open_paths` lets every member publish
anywhere under the root. Members that forward for each other may publish
the whole root anyway, since they carry the other members' paths: on a
forwarder session, and on a plain session with a member of the same site
while forwarding is on.

The peer group ends when its last handle drops, and its publications then
reach nobody. These rules apply:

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
- `Node::peer_group` with the options of the peer group that exists
  returns it, and fails with `PeerGroupExists` for other options.
  `Node::peer_group_at` finds the peer group at a root.
- The hints live under `<root>/.hint/`, and a publication there fails with
  `ReservedPath`.
- A node without a public IPv4 address has no site, and forwards nothing.
- A member whose node verifies tokens refuses a dial without one.
  `PeerGroupOptions::with_token` presents a token on every session the peer
  group dials. The node logs the first refusal at `warn`. A node also asks
  its own policy about the sessions it dials, so a verifying member needs a
  policy that admits its dials, such as a fallback for dialed sessions.

## Trust

A peer group rests on these assumptions:

- Members are trusted with each other's media. A member that forwards can
  change or forge another member's broadcast, and a viewer cannot check
  the content.
- The member list is trusted. Each node trusts its own list, and nothing
  checks that two members hold the same one.
- Hints are authentic, not truthful. Each member signs its hint, but a
  member can lie about its site, and so become the ingress of another
  site.
- The site salt is public. It is the peer group id, so a member that reads
  a hint can find the IPv4 address behind a site id by trying every
  address. Members reach each other directly anyway, so this matters only
  if a hint leaks.
- Media relays never see peer group media. Do not put a media relay's
  endpoint id in the member list: a relay that dials a member as an
  ordinary peer would read the peer group's publications and serve them to
  everyone it admits.

## Carry the hints yourself

With forwarding on, each member signs a hint that names its site, and the
other members need it to plan who pulls what. By default each member
publishes its hint on a track under the root, and dials every other member
to read theirs. An application that reaches every member already, such as
a room over gossip, carries the hints itself:

```rust,ignore
let options = PeerGroupOptions::default()
    .with_forwarding(true)
    .with_app_hints();
let group = node.peer_group("party", options)?;
// Send each new hint of this node to the other members.
let mut local = group.local_hint();
// And hand each hint that arrives from another member to the peer group.
let signer = group.apply_hint(&received)?;
```

`apply_hint` checks the hint's signature, its peer group and its expiry,
that its signer is a member, and that it is newer than the signer's last
one. It returns the signer, so compare it with the sender where the
application knows who sent it. The example
`iroh-live-node/examples/custom_group.rs` runs two members in one process
with a channel for the member list and the hints.

## How rooms use it

A room is a place people join with a ticket. It finds its members, shows
who is there, and carries chat and shared values. A peer group is the
lower layer under it: each room runs on a peer group at `rooms/<room id>`,
and the room sets the member list from its gossip announcements.
`Room::publish` publishes into that peer group, and the room carries the
hints over its gossip under the key `t`. `JoinOptions::with_forwarding`
turns forwarding on. Do not create a peer group
of your own that covers `rooms`: joining a room then fails with
`PeerGroupOverlap`. See [Run a room](../guides/rooms.md).
