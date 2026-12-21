# Site forwarding in peer groups

Site forwarding is experimental. The API and the layout of the hints may
change without notice. [Peer groups](../concepts/peer-groups.md) shows how
to turn it on and what it trusts. This page explains how it works.

A *site* is a set of members behind one network egress. With site
forwarding on, the members of a site pick, for each remote member, one of
them that pulls that member's broadcasts across the uplink once and serves
them to the other members at its site, which read them over the LAN. The
code calls that member the site's *ingress* for the remote member.

## The pieces

The code lives in `iroh-live-node/src/peer_group/`:

- **The site rule** (`site.rs`). `SiteRule::local_site` names this node's
  site, and `SiteRule::shares_site` decides whether a member shares it from
  the path iroh selected to that member now, as any open session with it
  shows. The built-in `DirectLan` names the site after the smallest public
  IPv4 address iroh learned from its relays, hashed with the peer group's
  root, and admits a
  member while the selected path is a direct path to a LAN address or to a
  global IPv6 address in one of the node's own `/64`s. A node without a
  public IPv4 address has no site and reads every member directly. The
  node's own addresses include those its relays report, so a relay can name
  a `/64`, and providers or VPNs that share a `/64` across tenants put them
  at one site. Such deployments pass their own rule.
- **Hints** (`hint.rs`). A member's hint names its site and says whether
  it is willing to pull for the site, which
  `PeerGroupOptions::with_ingress(false)` turns off, and whether the other
  sites may read it through their ingress, which `with_forwarded(false)`
  turns off, under a version byte and a sequence number that only grows. The application carries the hints, as rooms do
  over gossip, and attributes each to its sender, as it does the member
  list. `PeerGroup::apply_hint` takes the newest hint of each member,
  refuses one dated more than five minutes ahead, and drops a member's hint
  when the member leaves the list or sends an empty one. A newer hint it
  refuses as malformed, of an unknown version or dated too far ahead
  replaces the last one with a hint that names no site and keeps its
  sequence number, so the member is read directly. A room member with site
  forwarding off writes an empty hint for the first two minutes after it
  joins, which replaces a hint from an earlier join, and the others forget
  a member's hint when it leaves.
- **The plan** (`plan.rs`). A remote member is one whose hint names
  another site and lets it be forwarded; every other member is read
  directly. For each remote member, the willing members
  whose hints name this node's site and that the rule admits rank by
  rendezvous hashing over the root, the remote member and their own id,
  and the first is the ingress. Honest members of a site admit each other,
  so they compute the same plan without talking, and a member that joins
  or leaves moves only its own share. The scores are public, so a member
  that chooses its id can win the pick for any remote member it targets.
- **The driver** (`driver.rs`). One task per peer group recomputes the
  plan whenever the members, hints, addresses, sessions or paths change,
  at most once a second, so a flapping hint cannot move the grants and
  reads faster. It asks the rule which site members it admits, holds
  sessions with the admitted members and the remote members it pulls,
  backing off up to a minute for those it cannot reach, and dials a member
  that claims the site but is not admitted yet only if it ranks first for
  that member among the members it admits, so such a member is dialed
  once per site rather than by every member. It hands the grants below to
  the node state, and serves what it pulls. However the task ends while
  the peer group lives, a panic in the site rule included, it withdraws its
  grants and publishes a hint that is not willing, so its reads leave their
  ingress and its site stops picking it. The peer group asks the rule for
  the first hint before it takes the node state's lock, so a rule that
  panics then fails only that call.

## Grants

A peer group lives on a group's peer area, so the node cuts every grant
there to the holder's spot, `<root>/<id>`, and keeps that spot only for
members. Site forwarding adds two exceptions after that cut, both only for
sessions the node's policy decided on and never for a session in the media
relay role:

- A reader lets the member its plan names as the ingress for remote member
  C publish at C's spot, `<root>/<C>/...`, and only while the rule admits that
  member. A peer's own hint never grants it anything.
- An ingress offers the paths of the remote members it pulls only to the
  members the rule admits.

Both name only remote members' spots in the group's peer area, so they never
reach above a peer area, where a node refuses a grant, and never outside the
group's peer area. The ingress is trusted as a member that this node's own
rule admits and its own plan names, for one remote member's spot at a time,
not for a prefix as a media relay is. A reader's read through the ingress
claims the path for its owner, as any read does, and claims nothing for the
ingress.

## Serving

The route table serves a link only its local view, so the ingress
re-serves what it pulls as local routes. For each path C announces under
`<root>/<C>`, over C's own session or a media relay trusted with the path,
the driver claims the exact path, since a claim on the prefix would lose to
C's more specific route, and answers each request for that exact path with
the node's own read of it. A claim covers the paths beneath it too, so the
driver refuses a request for any of those: each would take one of the
node's read claims for C, and a member at the site could otherwise use
them all up. It mirrors at most 64 paths. The claims hide C's route in the
ingress's own table, so every few seconds the driver asks the route's link
whether it still serves each path. Only a refusal withdraws a claim, and a
route that comes back announces the same claim again, so readers keep their
reads.

Dropping a claim does not end what it serves. The driver drops the pull for
C and narrows the site members' grants in one step, so a member that leaves
the plan loses its reads over the ingress at once, and the ingress stops
pulling C.

## Reading

Where a peer group with site forwarding on lives, `Via::Any` first tries
the site's ingress for the member the path names, for a few seconds, then
the member itself and media relays trusted for the path. Only a read of a
member's spot in the group's peer area takes an ingress: a `.from` or
ticket read elsewhere, `Via::Direct` and `Via::Relays` never do. The read
reads over the ingress's session, so no other peer's route answers it. A
read over an ingress that ends moves to the member. While the plan names
an ingress and another link serves a read, as after such a fallback or when
the plan names a new ingress, the read waits for the ingress to serve the
path, probing it with the same backoff as any read of a covered path, up to
30 seconds, and moves to it once it does.

## Gaps

- No stall detection: a read over an ingress that is announced but sends
  nothing, or sends it late, stays there, so a hostile ingress can stall
  every remote member it serves. A read with `Via::Direct`, or a site rule
  that refuses the ingress followed by `PeerGroup::recheck_sites`, gets
  away from it, to the next ingress the rule admits or to the member. Room chat and values read with `Via::Any`, so there only
  the rule and `Room::recheck_sites` do.
- While the link a path came over is down or slow, the ingress cannot ask
  about the path, so it keeps the claim, and reads of a path the member
  dropped fail until the link answers again.
