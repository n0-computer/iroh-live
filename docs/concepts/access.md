# Access control

Access control in iroh-live answers two questions about each peer, from its
endpoint id. *Admission*: may the peer hold a session with this node?
*Authorization*: what may it read from this node, and what may it publish
into it?

## What goes into `NodeConfig`

Most programs need no setting at all. `NodeConfig::default()` lets every peer
read everything, and publish into the node only what the node reads from it.

| You | Put into `NodeConfig` |
|---|---|
| publish, or watch tickets | nothing |
| push to a media relay, or have a media relay pull a broadcast ticket | nothing |
| be rung for one-to-one calls | nothing: a running `CallService` reads each peer's call side |
| run rooms | the peer area `rooms/{group}/{peer}`, which `RoomsNode` declares for you |
| place names in another home area, or declare peer areas of your own | `with_home_area(prefix)`, `with_peer_areas(areas)` |
| admit only some peers, or ask a person | `with_policy(..)`, such as `Open(Grant::subscribe_only()).filter(..)` |

A subscription with a publisher, such as one to `live/<its id>/cam` or one
with `.from(peer)` or a ticket, lets the publisher publish that path for as
long as the subscription lives, whatever the policy grants, where the path
lies in the publisher's own spot or outside the node's peer areas. So two default
nodes read each other, and a peer announces nothing into a node that the
node does not read, unless the policy grants more. That added path is a
*claim*: a node holds at most 64 claimed paths, and 16 KiB of them, per
peer.

"Read everything" means every publication with the default audience. A
broadcast that should reach only some peers uses an audience, below.

## Policy and grant

A *policy* decides each peer when a session opens, and again when the
application asks or the decision expires. It returns a *grant*, two sets of
path prefixes: what the peer may read, and what it may publish. A rejection
closes the session. Policies compose: `Open(grant)`, a filter such as a
contact list, a queue that asks a person, or a token verifier.

```rust,ignore
// Admits only contacts, each to read everything and publish only what the node reads from it.
let config = NodeConfig::default()
    .with_policy(
        Open(Grant::subscribe_only())
            .filter(move |request| contacts.get().contains(request.peer())),
    );
```

The node then cuts every grant to the peer's spots in its
[peer areas](paths.md#peer-areas-and-spots), `live/<id>` by default. Inside a
peer area a peer publishes only at its spot, whatever the policy or a claim
grants. A grant of an area's root, `Grant::publish_under("live")`, lets each
peer publish at its spot there. A grant prefix above a peer area, such as the
empty prefix of `Grant::everything()`, is refused with the session, since a
prefix set cannot leave the other peers' spots out. To let peers publish
elsewhere, grant prefixes beside the areas, such as `studio`.

The node's [peer groups](peer-groups.md) add to what the policy grants. A
member reads under its peer group's root and publishes at its spot there on
any session the policy admits, and so a node that runs rooms lets each room
member publish into that room. While the peer group lives, a peer outside it
publishes nothing there, whatever the policy grants. To keep a member out,
reject its session.

## Audience

The grant is an upper limit for every path. A publication's *audience*
narrows it for one broadcast:

- `Audience::Granted`, the default, reaches every session whose grant covers
  the path, attached media relays included.
- `Audience::Peers(set)` reaches only the peers in the set, and never a
  media relay. The builder's `.audience(Audience::peers(peers))` sets one, and
  `Publication::set_audience` changes it, as calls do. An iroh-live media relay pulls in the
  media relay role, and a publisher on this version never offers a session
  in that role a `Peers` publication. Still, do not put a media relay's endpoint id in the
  set: another media relay may dial the publisher as an ordinary peer, or reach
  an older publisher, and then serve the broadcast to every session it
  admits.
- `Audience::PeerGroup`, from `PeerGroup::publish`, reaches the members
  of a peer group, and never a media relay. Peer groups are experimental,
  see [Peer groups](peer-groups.md).

When a set, a grant or a publication changes, the node updates every session
at once. A peer that loses a path stops reading it.

## Tokens

A *token* gives a peer rights that its endpoint id alone does not. iroh-live
supports two kinds:

- A *JWT* is a signed statement of the paths its holder may read and
  publish, with an expiry time. It is a bearer token: whoever holds it may
  use it. Browsers can present one.
- An *rcan chain* is bound to a key. An account key grants rights to a device
  key, and each holder can pass a narrower grant on. A copied chain is useless
  without the device's secret key. Only nodes can present one.

A node checks tokens with a policy that you set in code. The media relay
checks JWTs against a key file, and rcan chains against the principal keys
it trusts. [Use tokens](../advanced/tokens.md) shows both.

## The trust model

- The transport proves each peer's endpoint id. Nothing else a peer sends is
  authentic unless a token signs it.
- A peer cannot pose as another publisher. Inside a peer area, every grant
  is cut to the peer's *spot*, `live/<id>` by default. A peer group keeps
  its members to `<root>/<their id>` under its root, adds those spots for
  its members to every session the policy admits, and keeps every other
  peer out, see [Peer groups](peer-groups.md).
- A relay link sees every `Granted` publication, and may forward it to anyone
  the media relay admits. Attach only media relays that keep each publisher
  to its own spot. `iroh-live-relay` admits anyone when it is open, and
  only token holders and its public area when it is private.
- A read with a publisher takes the publisher's own sessions and the media
  relays trusted for its path, `live` by default and any prefix named with
  `MediaRelayConfig::with_trusted_prefix`. `Via::Direct` takes the
  publisher's sessions only. An untrusted media relay's announcements in an
  ungrouped peer area never enter the route table.
- A broadcast ticket is not a secret. A room ticket is: anyone who has it
  can join and read the room.
- A JWT is a bearer token: anyone who holds it may use it. An rcan chain
  works only for the endpoint its last link names, so give JWTs to browsers
  and chains to iroh clients.

## Where to go next

- [Paths and tickets](paths.md) explains peer areas, spots and the
  publication handle.
- [Control access](../advanced/control-access.md) has recipes: an open LAN,
  contacts only, asking the user, and tokens.
- The [`policy` API docs](https://iroh.live/api/iroh_live_node/policy/index.html) list the policies, events, limits and
  errors.
- [Authorization and audiences, explained](../internals/auth-explained.md)
  walks through one session's life.
