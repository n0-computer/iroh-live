# Peer groups and per-site forwarding

Peer groups are experimental. The API and the wire format of the hints may change
without notice. [Peer groups](../concepts/peer-groups.md) shows how to use one,
its rules and what it trusts. This page explains how forwarding works.

A *peer group* is a set of peers that share a path root, such as everyone in one
call. `Node::peer_group(root, options)` creates it, and the application supplies
the members with `PeerGroup::set_members`. The node trusts that list as given.
`PeerGroup::audience` admits exactly the members, and follows the list when it
changes. `.to_peer_group(&group)` on the publish builder sets that audience and
places the broadcast under the root. This is not the MoQ group, the run of
frames in a track.

Without peer groups, each member that reads a remote broadcast pulls its own
copy. Three members behind one office uplink read three copies of every
remote camera. With forwarding on, members behind one network egress form a
*site*. One member of the site pulls each remote broadcast once over the
uplink and serves it to the others over the LAN.

## How forwarding works

The code lives in `iroh-live-node/src/peer_group/`:

- **Hints** (`hint.rs`). Each member publishes a signed hint at
  `<root>/.hint/<member id>`, visible only to the members, as one frame per
  group of the track `hint`. It names the member's site, expires after two
  minutes, and is renewed every 30 seconds. A member drops another's hint
  as soon as its hint track ends, so a member whose peer group ends leaves
  the plan at once. The hint's fields are only appended, so an older member
  reads a newer member's hint.
- **App hints**. With `PeerGroupOptions::with_app_hints`, the application
  carries the hints, as rooms do over gossip. The node then publishes no
  hint track and dials no session to read one. `PeerGroup::local_hint`
  holds this node's hint, prefixed with its endpoint id, and
  `PeerGroup::apply_hint` checks another member's: its signature, peer
  group, expiry and signer, and that it is newer than the signer's last
  one. A hint that the application carries ends only by expiry.
- **Sites** (`site.rs`). A member's site is a hash of the smallest public
  IPv4 address its endpoint knows, salted with the peer group id, so every member
  behind one NAT lands on one site.
- **The plan** (`plan.rs`). For each path under the root, the members of a
  site pick one ingress by rendezvous hashing over the members whose hint
  names the site, so they agree without talking.
- **The driver** (`driver.rs`). One task per peer group publishes the hint, reads
  the other members' hints or takes them from `apply_hint`, follows the paths under the root, and holds a
  forwarder session with each remote member.

## Sessions and routes

A member dials each remote member a second time with `role=forwarder` in
the SETUP path, the `FORWARDER_ROLE` of `moq-ext-access`.
`ConnectOptions::with_forwarder` dials such a session. The remote member
offers its peer group publications on that session only, never `Peers`
publications. The dialer lands its routes as `Link::Local` at priority
-10, so it may serve them to its own site.

The ingress for a path also offers it on its plain sessions with same-site
members. Those routes rank at priority 0, above each member's own forwarder
route, so the site reads through the ingress and falls back to its own route
when the ingress goes away. A same-site publisher's broadcast arrives over a
plain LAN session and wins on cost.

An old node sends no role and publishes no hint. The other members read it
directly.

## Gaps

These are left out of the first version, each marked with a `TODO(groups)`
comment in the code:

- path conventions and forward classes for the paths under a root,
- a planned `via` in `Node::subscribe`,
- short idle timeouts on forwarder sessions, and closing the sessions the
  plan no longer needs.

`Subscription::serving_link` returns `None` for a forwarded route, since moq
reports it as local.
