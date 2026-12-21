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
`<root>/<its id>/`, and any other peer nothing. With
[site forwarding](#site-forwarding) on, a member also lets its site's
ingress publish at the spots of the remote members it reads through that
ingress. Once the peer group ends, the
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

## Site forwarding

A peer group is a full mesh: every member reads every other member over a
session with that member. Members behind one network egress, such as an
office or a household, then each pull their own copy of every remote
broadcast over the same uplink. With site forwarding on, the members of
one site agree, for each remote member, on one of them that downloads that
member's broadcasts once and serves them to the rest of the site over the
LAN. The API calls that member the site's *ingress* for the remote member.
It needs nothing outside the group, and nothing changes for a member alone
at its site. Site forwarding is experimental and off by default.

Turn it on when you create the peer group, and carry each member's hint to
the others over your app's own messages, which must tell the receiver who
sent each hint:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, node::site::PeerGroupOptions};

// On a node that declares `groups/{group}/{peer}`.
fn join(node: &Node, members: Vec<EndpointId>) -> Result<(), Box<dyn std::error::Error>> {
    let options = PeerGroupOptions::default().with_site_forwarding(true);
    let group = node.peer_group_with("groups/party", options)?;
    group.set_members(members);
    // Send `group.local_hint()` to the others whenever it changes, and hand
    // each hint you receive from `member` to `group.apply_hint(member, &hint)`.
    Ok(())
}
```

Rooms carry the hints over their gossip: join with
`RoomService::join_with(&ticket, name, JoinOptions::default().with_site_forwarding(true))`.
Reads need no change. In the group's peer area, `Via::Any`, the default,
first tries the member of the site that serves the remote member's broadcasts,
then the remote member itself, then a trusted media relay. A read that had
to fall back moves to the serving member once it serves the broadcast. A
member on a metered or slow link can take part in its site without ever
being picked to serve the others: pass `with_ingress(false)` on
`PeerGroupOptions` or `JoinOptions`. A member that wants every other site to
read it directly passes `with_forwarded(false)`.

Who shares a site is the *site rule's* call. The built-in `DirectLan` names
the site after the node's public IPv4 address, and admits a member only
while iroh's selected path to it runs directly to a LAN address, or to a
global IPv6 address in the node's own `/64`. An address cannot tell a LAN
from a VPN, a cloud network, a container bridge, a shared Wi-Fi or a `/64`
a provider shares between customers, so `DirectLan` admits members there
too.
Pass your own `SiteRule` with `with_site_rule` when your app knows better,
such as from a list of the devices at each office. A member's hint says
which site it claims and whether it may be read through an ingress, and
the node picks its ingress only among the members its own rule admits.

Site forwarding and trusted media relays work together: an ingress reads a
remote member like any other read, so with a trusted media relay attached
it may pull from the relay, and it still serves its site over the LAN.
Site forwarding cuts what each site's uplink carries, and a media relay
cuts what each publisher uploads.

## Trust

A peer group rests on these assumptions:

- Members are trusted with each other's media.
- With site forwarding on, a member trusts the site's ingress for a remote
  member with everything it reads of that member: the ingress can
  withhold, delay or alter what it serves, and announce broadcast names
  the remote member never published, all under that member's paths. In a
  room this covers the member's chat and values too. Reads fall back to
  the member only when the ingress stops serving, not when it stalls or
  serves altered media; `Via::Direct` reads the member alone. A room reads
  chat and values with `Via::Any`, so an ingress that stalls a remote
  member mutes that member's chat and values at every member of the site
  that reads through it, until that member's site rule refuses the ingress
  and `Room::recheck_sites` asks the rule again. The reads then move to the
  next ingress the rule admits, or to the member, so the rule has to refuse
  every ingress it distrusts.
- Any member the site rule admits can make itself the ingress for any
  remote member it targets, since it can choose its endpoint id so that
  it wins the pick. With `DirectLan`, any member that can receive at an
  address on the site's network, such as through a UDP forwarder there,
  can so stand in for every remote member. Behind a NAT or proxy that
  rewrites inbound source addresses into private space, such as rootless
  container port publishing or a Kubernetes service with the `Cluster`
  traffic policy, any member at all can. In a room, anyone who holds the
  ticket is a member.
- The ingress reads a remote member as any of its own reads, so through
  the media relays it trusts, not those the reader trusts.
- Only a member whose hint names another site and lets it be forwarded
  counts as remote. A member with site forwarding off, without a site or
  with `with_forwarded(false)` is never read through a site's ingress. It
  changes that only with a new peer group, as a room does when it is left
  and joined again, and the others go by its old hint until they take the
  new one.
- A member that drops another from its member list stops serving it, but
  the dropped member keeps reading it through its site's ingress while
  that ingress lists it. Removing a member has to reach the members at its
  site too, which rooms do through their gossip.
- A hint carries the member's site, which `DirectLan` derives from the
  public IPv4 address and the root. Members know the root, so any member
  can recover every other member's public IPv4 address from its hint.
- Each member still publishes only at its own spot, a node lets its
  ingress publish only at the spots of the remote members it reads through
  that ingress, and a read outside the group's peer area, such as a
  `.from` or ticket read of `studio/main`, never goes through an ingress.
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
