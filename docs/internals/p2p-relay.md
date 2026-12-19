# Peer-to-peer and the media relay

## Direct connectivity

iroh connects peers directly when it can. Two machines on one network reach
each other over the local link, and hole punching opens a direct UDP path
through most NATs. When that fails, traffic goes through an iroh relay, which
forwards opaque packets and adds its own round trip.

The media pipeline does not see the change. It sees a different round trip and
bandwidth, and the publisher's delivery estimate follows the bandwidth, which
is what [adaptive rendition switching](adaptive.md) reads. The link monitor in
`iroh-live-node/src/link/sampler.rs` counts every change of selected path as a
new path generation, and the selector forgets what it learned on the old path.
The monitor's `link sample` TRACE log says whether the selected path goes
through an iroh relay.

An iroh relay and the media relay are unrelated.
[iroh relays and media relays](../concepts/relays.md) tells the two apart.

## iroh-live-relay

Browsers cannot dial an iroh endpoint. WebTransport gives a page a QUIC
connection, not an endpoint, so there is no hole punching and no way to accept
a connection. `iroh-live-relay` runs a `moq_relay::Cluster` behind a
WebTransport listener and an iroh endpoint, so a broadcast that arrives over
one is reachable from the other. Browsers come in through moq-tokio's server,
and iroh clients through the media relay's own iroh session handler
(`src/iroh_sessions.rs`), which `Relay::mount` adds to the endpoint's router.

The handler accepts iroh sessions itself, so iroh has authenticated each
client's endpoint id. It decides each client with a policy, as a node does,
after the client's MoQ SETUP. An open media relay lets a client read the
whole cluster and publish only at its spots, `live/<id>` by default. The
relay declares the peer areas `live/{peer}`, `rooms/{group}/{peer}` and each
`--peer-area`, refuses a grant that publishes above one, and cuts every
other grant to the client's spots, as a node does. A
private media relay, with any `--auth-*` or `--rcan-*` flag, gives a client
with a valid JWT or rcan chain what the token grants, and a client without
one the public prefixes or nothing. The media relay asks a session to reconnect when
its grant expires, and decides live sessions again when the key
file or the policy changes, so the client redials with a
fresh token. Browsers go through moq-relay's admissions, which the media
relay answers with the open grant or the browser's JWT. The
[`iroh-live-relay` reference](../reference/relay.md) lists the flags, and
[Run a media relay](../guides/run-relay.md) covers deployment.

## Pull on demand

The media relay does not need to know a publisher in advance. A session
may ask for a name that parses as a `BroadcastTicket`. If its token allows
the pull, with a chain that grants `read` and `use` on the ticket's path,
or the media relay runs with `--auth-open-pulls` and admits the session to
read the path, the media relay subscribes to the ticket's broadcast
through a node of its own (`src/pull.rs`). `pull::Limits`, public as
`PullLimits`, caps the pulls in total and per client, and rate-limits
each client's new dials. That node uses the cluster origin as its route
table (`NodeConfig::with_route_table`), so the publisher's session announces the
broadcast straight into the cluster at its own path, with no copy. The
media relay pulls only a ticket whose path lies in the publisher's spot in an
ungrouped peer area, such as `live/<peer>/<name>`, and refuses any other
ticket with `NotOwner`. The session that named the ticket is
served the cluster with a mount at that name (`origin::Producer::mount`),
so it reads the broadcast under the name it asked for. From then on it is
ordinary media relay fan-out: a second viewer of the same ticket shares
the first one's upstream session. A session that may read the ticket's
path but not pull it gets the same mount without a pull, so it reads what
the publisher pushed.

Concurrent pulls for one ticket share one dial, so two browsers that arrive
together open one upstream session. The pull node runs in the media relay
role on a base grant of nothing, so each pull's read claims the pulled path. The session's grant then lets
the publisher announce only the pulled paths, so the cluster carries only the
broadcasts the tickets name. The media relay dials with that grant, which the
session enforces from before its handshake, and a pull that joins a live
session widens it. A pull ends once no session has named the ticket for ten
seconds, which lets a page reload reuse it. Its path then leaves the grant and
the cluster. When the last pull of a publisher ends, the media relay
closes its session with that publisher.

## Publishing to a media relay

A publisher reaches a media relay through a relay link, which
[the transport page](transport.md#relay-links) describes.
[Publish through a media relay](../guides/publish-through-relay.md) has the
workflow.
