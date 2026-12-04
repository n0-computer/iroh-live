# Access control

Access control in iroh-live answers two questions about each peer, from its
endpoint id. *Admission*: may the peer hold a session with this node?
*Authorization*: what may it read from this node, and what may it publish
into it?

## What goes into `NodeConfig`

Most programs need no setting at all. `NodeConfig::default()` lets every peer
read everything and publish nothing into the node, and
`Node::subscribe_ticket` lets a ticket's publisher publish its one path while
the subscription lives.

| You | Put into `NodeConfig` |
|---|---|
| publish, or watch tickets | nothing |
| push to a media relay, or hand out relay tickets | nothing |
| make or answer one-to-one calls | `with_publish_own_paths()`, since the other side publishes into this node |
| run rooms | nothing: each room's peer group grants its members their room paths |
| name broadcasts with a convention of your own | `with_paths(convention)` |
| admit only some peers, or ask a person | `with_policy(..)`, such as `PublishOwnPaths(rule).filter(..)` |

`with_publish_own_paths()` lets each peer publish at the paths it owns: under
`live/<its id>/` with the default convention. An explicit `with_policy`
replaces it.

"Read everything" means every publication with the default audience. A
broadcast that should reach only some peers uses an audience, below.

## Policy and grant

A *policy* decides each peer when a session opens, and again when the
application asks or the decision expires. It returns a *grant*, two sets of
path prefixes: what the peer may read, and what it may publish. A rejection
closes the session. Policies compose: `PublishOwnPaths`, a filter such as a
contact list, a queue that asks a person, or a token verifier.

```rust,ignore
// Admits only contacts, each with the grant of its own live paths.
let policy = PublishOwnPaths(LivePaths::default())
    .filter(move |request| contacts.get().contains(request.peer()));
```

## Audience

The grant is an upper limit for every path. A publication's *audience*
narrows it for one broadcast:

- `Audience::Granted`, the default, reaches every session whose grant covers
  the path, attached media relays included.
- `Audience::Peers(set)` reaches only the peers in the set, and never a
  media relay. The builder's `.to_peers(peers)` sets one, and calls and
  rooms use one they keep changing. An iroh-live media relay pulls as a
  forwarder, which never sees a `Peers` publication. Still, do not put a
  media relay's endpoint id in the set: another relay may dial the
  publisher as an ordinary peer, and then serve the broadcast to every
  session it admits.
- `Audience::PeerGroup`, from `.to_peer_group(&group)`, reaches the members
  of a peer group, also when they forward for each other, and never a
  media relay. Peer groups are experimental, see [Peer groups](peer-groups.md).

A path with a segment that starts with `.`, such as a peer group's hints
under `<root>/.hint/`, is left out of a default listing on every reader:
an application that lists a root does not see it. A node still announces
it to every session that its grant and its audience admit, media relays
included for a `Granted` one, and anyone those admit may subscribe to it by
name. A dot is not a privacy boundary: keep a path from a peer with the
grant or the audience. Do not put a media relay's endpoint id in a peer
group's member list, for the same reason as with `Peers`.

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
- A peer that may publish only under its own id cannot pose as another
  publisher. The ownership rules keep peers to their *own paths*, the paths
  that name its endpoint id, such as `live/<id>/...`. A peer group keeps
  each member to `<root>/<member id>/...`.
- A relay link sees every `Granted` publication, and may forward it to anyone
  the media relay admits. Attach only media relays that keep each publisher
  to its own paths. `iroh-live-relay` admits anyone when it is open, and
  only token holders and its public area when it is private.
- A broadcast ticket is not a secret. A room ticket is: anyone who has it
  can join and read the room.
- A JWT is a bearer token: anyone who holds it may use it. An rcan chain
  works only for the endpoint its last link names, so give JWTs to browsers
  and chains to iroh clients.

## Where to go next

- [Paths and tickets](paths.md) explains conventions, ownership and the
  publication handle.
- [Control access](../advanced/control-access.md) has recipes: an open LAN,
  contacts only, asking the user, and tokens.
- The [`policy` API docs](https://iroh.live/api/iroh_live_node/policy/index.html) list the policies, events, limits and
  errors.
- [Authorization and audiences, explained](../internals/auth-explained.md)
  walks through one session's life.
