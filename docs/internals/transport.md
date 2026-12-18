# The node and its transport

`iroh-live-node` is the node. It holds a node's route table, its
publications, its sessions with peers and its links to media relays. It sits on
`moq-transport-iroh`, which turns an iroh connection into a moq-net session.
That crate knows nothing about nodes, routes or publications.

For MoQ itself, read [the moq-lite layer
page](https://doc.moq.dev/concept/layer/moq-lite) and [the iroh transport
page](https://doc.moq.dev/concept/layer/iroh) upstream.

## Paths

`Node::publish(name)` places a name at the node's spot in its home area,
`live/<id>/<name>` unless `NodeConfig::with_home_area` sets another, and
`Node::publish_at(path)` takes a full path. Rooms place names in their own
peer area, `rooms/<room id>/<id>/<name>`, as
[Paths and tickets](../concepts/paths.md) describes. A broadcast has
the same path over every link, which lets the route table hold several routes
to it.

## One route table, fed by every link

Every link announces straight into the node's route table. A route records the
link it came from, the peer's *hop* and the link's *cost*. A hop is the id a
node declares for itself in its announcements. The node derives its own from
its endpoint id, so a media relay recognizes its routes after a restart. A direct
session costs 1 and a relay link 10, and moq serves the cheapest route.

Each link serves only the table's *local view*: the node's own publications,
without the routes it learned from its links. So a route learned on one link
is never offered on another, and the node carries no traffic between its
links.

An *instance* is one announcement of a broadcast by its publisher. It can
reach the node over several routes, such as a direct session and a media relay
link. When the serving route dies, moq moves to another route of the same
instance, and the broadcast does not end. When another instance takes the
path over, moq hands it out and the subscription moves to it.

When the instance's last route goes, the broadcast ends. The subscription
waits 100 ms, so that a successor can announce, such as a second session with
the publisher. Then it asks the table again, and ends if no route serves the
path. A `remote_broadcast()` of the subscription follows its broadcasts and
ends with it, see [Subscribing](subscribe.md).

The node can say which link serves a path (`Subscription::session`,
`Subscription::serving_link`), from the hop of the serving route. `None`
means no link: the path is the node's own publication, or no route is
announced yet. A media relay that declares a hop of its own is matched to
its relay link only while exactly one relay link feeds the table.

A `Via::Direct` subscription reads a path over the publisher's session
only. moq-lite-07 identities are claimed text, so any peer or media relay granted a
path can announce it under another publisher's identity, and the table ranks
such a route like any other. A direct read therefore never reads through the
table, and sends every request straight to the session's peer. A route at the path only
prompts it to ask the peer for the broadcast's track listing over the session.
It returns once the peer answers, and otherwise asks again on the next route
change, or after a second while a route covers the path, so another link
announcing the path first cannot end the wait. When the session ends, the
subscription moves to another open session with the publisher that serves the
path, and ends if there is none. Calls and ticket pulls read this way.
Every read under a peer group's root, rooms included, reads over one session
too: the member's, or that of a media relay attached as trusted (see
[Peer groups](../concepts/peer-groups.md#trusted-media-relays)).

Outside peer group roots, `Node::subscribe` with the default `Via::Any`
reads through the table instead, so once
the direct session goes it moves to a relay route of the same identity. That
route is trusted by its identity claim alone.

## What a peer may announce

A direct session's routes enter the table only within the session's grant.
The node's policy decides the grant for each peer. The default policy grants
`Grant::subscribe_only()`: a peer may read anything and publish nothing.
Each peer group lets its members publish under `<root>/<member>/`, and a
subscribe that may dial the publisher claims the path it reads when the
publisher owns it, so that one path enters the table while the subscription
lives. Nothing else a peer announces enters the table unless the policy
grants it.

The table is shared by everything on the node, and answers a ticket without
dialing. A peer whose grant let it announce another publisher's path could
stand in for that publisher, so the node cuts every grant to its peer areas:
inside a peer area a peer publishes only at its spot, and a grant above one
is refused. A media relay forwards other publishers' broadcasts, so the node
trusts it only for the prefixes it names, `live` by default: an untrusted
relay's announcements in an ungrouped peer area never enter the table, and
a read with a publisher never takes an untrusted relay. Trust only media
relays that keep each publisher to its own spot.

`Node::subscribe(path)` resolves a path in the table. If there is no route
yet, it reaches out as its `Via` says: dial the publisher, wait for a
media relay, or both.

## Publications and audiences

`Node::publish(name)` and `Node::publish_at(path)` return a `PublishBuilder`,
whose terminals create a broadcast in the route table and return a
`Publication`. Its `broadcast()` is what the broadcast was built into, the
producer itself or a `LocalBroadcast` on it. moq-net creates every broadcast inside an origin, and the route table is
the only one. So peers read the broadcast itself, with nothing copied in
between.

Every terminal fills the broadcast before it is announced, so no reader
finds it without its first tracks. The fill runs before the node takes its
lock, so it may fail or call back into the node without harm:

- `build` builds the body, such as a `LocalBroadcast`, from the producer.
- `build_with` runs a closure of the caller's.
- `build_value` publishes one latest-value JSON track through a
  `ValueWriter`, which stamps each update. `Subscription::value_track` reads
  such a track on the other side with a `ValueReader`, which reopens the
  track on each broadcast the subscription follows and ends only when the
  subscription closes.

The node's registry holds no `Publication` handle, so the last one to drop
unpublishes it.

moq enforces who sees a publication, through its per-session authorization.
Every session enforces it locally, on every protocol version, as client and
as server. The node authorizes each session before its handshake, so its
first announcements already keep to it.

The grant's subscribe half lists the paths of the publications whose
audience includes the peer, within the session's `Grant`, each as a prefix.
The audience is `Granted`, a watched set of `Peers`, or a peer group's
members. A relay link sees every `Granted` publication and never a `Peers`
one, which a media relay would forward to anyone. It sees peer group
publications only when attached as trusted, to fan them out.

The node works the grants out again on these events: a publication is added
or removed, an audience changes, the policy decides a peer again, or a
session or relay link is added. It re-authorizes each session whose visible
paths changed. A narrower grant retracts the path from the peer, and resets
what the peer reads there with `Unauthorized`. A wider one announces the path
again. The rest of the session carries on.

The route table also holds every publication of the node, whatever its
audience. So `Node::subscribe` resolves a node's own private publication
locally. Audiences bound peers, not the node.

## Sessions and admission

`Node::connect(peer)` dials a peer and returns a `Session`. If a session with
the peer exists, it returns that one, and concurrent dials share one. Two
peers that dial each other at the same moment keep both sessions.

`Node::mount` adds the node to the application's `RouterBuilder` under
`ALPN`, moq-lite-07. A node that is never mounted refuses every incoming
connection. `Node::sessions()` watches the open sessions, and
`Node::accepted()` yields each accepted one once.

After the peer's setup, the node asks its policy whether to admit the
session, and with which grant. It asks the same before it dials a
peer, and a rejection then fails the dial with `Error::Rejected`. Without a
policy, every session is admitted with `Grant::subscribe_only()`. Each
decision may take up to the timeout `NodeConfig::with_decide_timeout` sets.

The node keeps the policy's grant for each session. The *session grant* is
that grant plus the peer's claims and its peer groups' spots, cut to the
peer areas. The
node asks the policy again when the grant expires, and when the application
calls `Node::reauthorize`. A new decision replaces the grant, and a
rejection closes the session.

One decision per session runs at a time, and at most 16 run at once. A
trigger that arrives during a decision makes the node ask once more
afterwards, so no change is lost. A `reauthorize` call also re-decides every
session whose first decision was still running, so no session keeps rights
from before the call. [Control access](../advanced/control-access.md) describes
the policies from the application's side.

## Link measurements

Each session runs a connection monitor. Every 200 ms, it reads moq-net's
session statistics into a `NetworkSample`, the input of the adaptive crate.
The sample holds these figures, each an `Option` that reads `None` until
measured:

- the round trip, and the minimum round trip over 15 s;
- the loss rate, throughput and send rate over 2 s;
- the peer's delivery estimate;
- whether the path goes through an iroh relay;
- a path generation, which a switch to another QUIC path bumps, starting the
  history over.

`Subscription::serving_link()` returns the `ServingLink` (`id`, `kind`,
`sample`) of whichever link serves the subscription, and
`Subscription::session()` the direct session that serves it.
`Session::sample()` returns the latest sample of a session the application
holds, and `Session::moq()` the moq-net session the monitor reads. The
facade hands the sample to the player, and counts a change of serving link
as a new path generation too. The monitor logs every sample at TRACE as `link sample`.

The node keeps no list of network paths of its own. `Session::connection()`
is the iroh connection, and its `paths()` and `paths_stream()` give each
path's remote address, selection and round trip. `Session::network_paths()`
returns a `NetworkPath` summary of each open path, the selected one first.

## Relay links

`Node::attach_relay(MediaRelayConfig::new(url))` attaches to a media relay at an
`iroh://` URL, dialing it through the node's own endpoint. A node attaches to
media relays over iroh only and refuses any other scheme with
`Error::InvalidRelayUrl`.

The link runs moq-net's connect policy, `moq_net::Reconnect`. It redials with
jittered backoff, and on a GOAWAY it dials the replacement while the old
session drains. The policy gives up when its first round of dials reaches no
media relay, or when the media relay refuses tokens that have not changed
since. The link then starts it again after a pause that doubles from
1 s to 30 s, so it stays attached to a media relay that is down when it
attaches.
`MediaRelayLink::status()` watches its `MediaRelayStatus`.

Publications with the `Granted` audience go to the media relay.
The link's mode, from `MediaRelayConfig::with_mode`, defaults to
`MediaRelayMode::PublishAndRead`, which feeds every route the media relay knows into the node's route table. A node
that only publishes through the media relay sets `MediaRelayMode::PublishOnly`,
and the media relay then may publish nothing into the node. In
`MediaRelayMode::ReadOnly` the node offers the media relay nothing.

The tokens `MediaRelayConfig::with_token` adds are presented on every dial,
the first in the MoQ SETUP as the connection credential. A `jwt` already in the URL wins.
`MediaRelayLink::tokens()` returns the link's tokens, and `Tokens::set` replaces them for the live session and every later dial. A media
relay that refused the old tokens is dialed again at once. The link presents
new tokens on the live session in band, on AUTH streams.
`iroh-live-relay` takes no in-band tokens on its iroh sessions and answers
them as unsupported, so the link keeps its session and presents the new
tokens on the redial the relay asks for when the old token expires.

`NodeConfig::with_route_table` hands the node an existing route table instead of a new
one. `iroh-live-relay` gives its pull node the cluster origin this way, so a
pulled broadcast lands in the cluster when the publisher's session announces
it. The node still serves only the table's local view within each session's
grant, so its peers never see the rest of the cluster.

A relay link runs the same monitor over its current MoQ session.
`Subscription::serving_link()` returns its sample while the media relay serves the
subscription. `relayed` is always false there, and each reconnect starts a new
path generation.

## ALPN negotiation

iroh peers speak one MoQ version, moq-lite-07, under `moq_transport_iroh::ALPN`.
A node and the media relay mount their handlers under it, a dial offers only
it, and `Transport::new` refuses any other ALPN with `UnsupportedAlpn`, which
the node wraps as `Error::Transport`. A peer on moq-lite-06 or older cannot
connect. `moq_transport_iroh::versions()` names the version for a moq-net
`Client` that dials another way.

On moq-lite-07 the peer answers the dialing side's connection credential with
the grant it earned, and moq-net holds what the dialing side publishes to that
grant. Published from a `Link::Local` handle, a broadcast outside the grant
closes the session. A node serves every publication a peer may read and leaves
it to the peer to take what it accepts, so it serves each session from its
table tagged with the session's link, `Link::Peer` for a direct session and
`Link::Upstream` for a relay link. moq-net then leaves such a broadcast off the
session.

MoQ runs on raw QUIC, which has no request URI. So the request path and the
token travel in the MoQ SETUP. The dialing node sets the token with moq-net's
`Client::with_token`, and the accepting node reads it as
`SessionRequest::token`. That falls back to a `?jwt=` query in the setup path,
where clients outside iroh on older versions put the token.

An application that runs moq-net's client or server itself gets the same
negotiation from `moq_transport_iroh::Transport`. `Transport::connect` dials a
peer, and `Transport::new` wraps a connection that is already open.
`iroh-live-relay` accepts its iroh sessions through `Transport::new`.

## The poll transport

moq-net runs sessions over a poll-based transport interface.
`moq_transport_iroh::Transport` implements it on iroh's connection and
streams directly. Stream reads and writes poll iroh's streams. Accepts, opens,
datagram reads and the connection close are iroh futures that borrow the
connection. So the transport stores one future per operation, built on a
clone of the connection and shared by every task that polls it.

Some details of the interface:

- The wire counters come from the connection's UDP statistics.
- The transport reports no probe target and no receive window. iroh's
  congestion controller takes no target, and iroh does not report the
  windows in force.
- It exports keying material from the connection's TLS secrets, the same
  bytes at both ends and different bytes for every other session.
- A send stream dropped before it is finished is reset with code 0, so the
  peer never reads a truncated stream as complete.

### Send groups

moq-net opens one *send group* per subscription. A higher-priority group
preempts every lower one, and groups of equal priority share the bytes.
Inside a group, streams go in their own order, the newest group of a track
first. The control streams belong to no group and go before all of them.

Without send groups, moq-net ranks every group stream of the session in one
queue, and the older of two equal-priority subscriptions goes first. Under a
held bandwidth cap that starved a rendition switch. The replacement's first
group waited behind the old rendition's backlog, which never drained.

iroh schedules a stream by an `i32` urgency, higher first. Streams of one
urgency are sent round robin while they are incremental in the sense of
RFC 9218. noq, the QUIC implementation inside iroh, makes streams incremental
by default, and moq-transport-noq, whose streams moq-transport-iroh uses,
sets the flag on every send stream. Its `SendGroup` packs moq-net's two levels into the urgency:

| Stream | Urgency |
|---|---|
| ungrouped, at priority `p` | `2^29 + p`, above every group |
| grouped, in a group at priority `g`, at tier `t` | `16 * g + (15 - t)` |

A stream's *tier* is its rank by order within its group. The streams with the
group's highest order are tier 0, the next distinct order tier 1, up to tier
15, which the rest share. So the heads of equal-priority groups share one
urgency and split the bytes, and a group's older streams wait for its head.
A higher-priority group outranks every tier of a lower one. A stream joining,
leaving or moving reranks its group. Datagrams ignore their group, since iroh
queues them apart from streams.

The mapping has these limits:

- A new urgency reaches data a stream already queued only at that stream's
  next turn, since noq keeps a queued stream at its old urgency. A
  lowered urgency applies after one more turn. A raised one may wait as long
  as anything above the old urgency has data queued, as on a link held at
  its cap. A rendition switch is not affected, since it opens new streams,
  which are queued at their urgency from the start. A fix needs a change in
  noq.
- kuic, the QUIC stack behind moq-tokio, schedules groups with deficit round
  robin, which the mapping only approximates. Fairness is per stream
  and per turn, not per group and per byte, and only between streams of one
  tier. When a group's head has nothing queued, its next stream waits behind
  the other groups' heads. For live media that holds back a group's backlog
  first, which the newest-first order asks for anyway.

## Errors

`iroh_live_node::Error` is the crate's one error type. It covers dial and
handshake failures, refused sessions, and a path that was never announced or
cannot be resolved. It also covers a publication that already exists, a grant
that does not cover a path, and shutdown. moq-net's own errors stay typed:
`Error::Moq` holds a `moq_net::Error` when moq-net refuses an operation, such
as a path that does not parse.

## Where in the code

- `iroh-live-node/src/route.rs`: the route table, hops and costs, the
  subscribe builder and its `Via`, and the 100 ms re-ask (`REASK_PAUSE`).
- `iroh-live-node/src/state.rs`: the policy's grant per session, the session
  and link grants with the cut, and the `reauthorize` counter.
- `iroh-live-node/src/peer_area.rs`: `PeerArea` and `PeerAreas`, the cut,
  and where claims and trusted prefixes may lie.
- `iroh-live-node/src/reauth.rs`: the deadline that re-decides a session when
  its grant expires.
- `iroh-live-node/src/link.rs`: the connection monitor and its 200 ms
  samples.
- `iroh-live-node/src/relay.rs`: the `iroh://` relay link and its restart
  pause.
- `iroh-live-node/tests/origin.rs`: tests of the moq behavior the route table
  relies on.
- `moq-ext-access`: `Grant`, `SessionRequest`, `Audience` and
  `visible_paths`, the rule that turns publications into a link's visible
  paths. `iroh-live-node` re-exports them for endpoint ids.
- `iroh-live/src/network.rs`: hands the serving link's sample to the player.
- `moq-transport-iroh/src/`: the poll transport on iroh connections.
- `moq-transport-noq/src/`: the ALPN, streams, `SendGroup` and the poll
  transport on plain noq connections.

## The facade

`iroh-live` holds `CallService`, `RoomsNode` (with the `rooms` feature), the
extension traits below and the re-exports. It is the only crate that joins
the media crates to the node. `PeerAreas` and `EndpointConfig` live in
`iroh-live-node`, so a service without media, such as `iroh-live-relay`, uses
them without the facade. [Nodes, sessions and routes](../advanced/nodes.md)
and [Paths and tickets](../concepts/paths.md) describe how an
application uses it.

`subscription.remote_broadcast()`, from the extension trait
`iroh_live::media::SubscriptionExt`, reads the media of a subscription
without waiting for the catalog. It works for a subscription from a ticket, a
room or `Node::subscribe`. The broadcast follows the path through the route
table and carries the serving link's measurements. So `remote.play(config)`
starts a player that adapts with nothing further to wire.
`room.remote_broadcast(peer, name)`, from `iroh_live::media::RoomExt`, does the same for
a room member's broadcast and subscribes again while the member lists it,
handing each new subscription to `RemoteBroadcast::from_consumers`.

The facade's error is `iroh_live::Error`:

- `Node` wraps an `iroh_live_node::Error`.
- `Endpoint` wraps an `EndpointError`, which is `SecretKey` or `Bind`.
- `Media` wraps a `moq_ext_sources::Error`, which `moq-ext-player` and
  `moq-ext-publisher` re-export. It exists with the `player` or `publisher`
  feature.
- `Rooms` wraps an `iroh_live_rooms::Error`, with the `rooms` feature.
- `Calls` wraps an `iroh_live::calls::Error`.

Audiences, admission, media relays and routes belong to
`iroh-live-node`, which the sections above describe. A call is one broadcast per side, shown
only to the peer it rings. [Authorization and audiences,
explained](auth-explained.md#calls) follows a call through the access model.
