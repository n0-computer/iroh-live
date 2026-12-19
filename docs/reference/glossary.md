# Glossary

These docs use each term below in one meaning only.

| Term | Meaning |
|---|---|
| Access mode | Whether a media relay is *open*, verifying no tokens, or *private*, admitting token holders and its public area. See [Access](relay.md#access) |
| Audience | Who sees one publication: every granted session (`Audience::Granted`, the default), a set of peers (`Audience::Peers`), or a peer group's members (`Audience::PeerGroup`, from `PeerGroup::publish`). See [Access control](../concepts/access.md#audience) |
| Authorization | Deciding what a peer may read and publish: a policy returns a grant for each session |
| Bootstrap member | A member listed in a room ticket, through which a new member joins the room |
| Broadcast | A named set of tracks that one node publishes, such as a camera's video and audio. See [Broadcasts](../advanced/broadcasts.md) |
| Call ticket | A broadcast ticket for a peer's `call` path, as `irl call` prints it. See [Paths and tickets](../concepts/paths.md#broadcast-tickets) |
| Capability chain | An rcan chain: links from a principal to the key that holds it, each the same grant or a narrower one. A token for iroh clients. See [Use tokens](../advanced/tokens.md#delegate-with-rcan) |
| Catalog | The track that describes a broadcast's other tracks: codec, size, bitrate |
| Claim | A path, and every path beneath it, that a subscription with a publisher lets the publisher publish into the node while it lives, including while it waits for the path. Only in the publisher's own spot or outside every peer area. See [Access control](../concepts/access.md) |
| Endpoint | iroh's QUIC socket with a key pair. One node runs on one endpoint |
| Endpoint id | The public key of an endpoint, which identifies a node. Not "node id" or "peer id". See [Nodes, sessions and routes](../advanced/nodes.md) |
| Grant | What a session may read and publish, as two sets of path prefixes, and until when. A publish prefix above a peer area is refused |
| Group | A run of frames in one track that a reader can start at. A video group starts with a keyframe. A late reader skips to the newest group. Not a peer group |
| Home area | The ungrouped peer area where `Node::publish(name)` places `<home>/<this node's id>/<name>`, `live` by default (`NodeConfig::with_home_area`). See [Paths and tickets](../concepts/paths.md#the-home-area) |
| Hosted media relay | A media relay that the n0.computer team runs for you. In private preview. See [Hosted media relays](../hosted/relays.md) |
| Identified client | A client of a media relay that proved its endpoint key in the handshake, such as an iroh node. See [Access](relay.md#access) |
| Instance | One announcement of a broadcast by its publisher. It can reach a node over several routes, and a subscription moves between them. See [Nodes, sessions and routes](../advanced/nodes.md#switching-routes) |
| iroh relay | A server of iroh's that forwards encrypted QUIC packets between two endpoints that cannot reach each other directly. iroh uses one by itself when hole punching fails. It cannot read the media. See [iroh relays and media relays](../concepts/relays.md) |
| Ladder | The renditions of one source |
| Media relay | A MoQ server that receives a broadcast once and forwards it to many viewers, browsers included. `iroh-live-relay` is iroh-live's, and moq-relay is another. It reads the media it forwards. See [iroh relays and media relays](../concepts/relays.md) |
| Media relay role | What a node that passes what it reads on to others, such as a media relay pulling a ticket, says in the SETUP path of the sessions it dials (`role=media-relay`). A publisher then offers that session only its `Granted` publications. Set with `NodeConfig::with_media_relay_role` |
| Member | A node in a room. Not "participant". See [Calls and rooms](../guides/calls-and-rooms.md#rooms) |
| MoQ | Media over QUIC, the publish and subscribe protocol iroh-live speaks |
| Node | The iroh-live state on one endpoint: route table, publications, sessions, policy |
| Path | The name of a broadcast, such as `live/<endpoint id>/hello` |
| Pattern | A path with wildcards, `*` for one segment and `**` for the rest, as moq-auth writes token claims. iroh-live reads `foo/**` as the prefix `foo`, and refuses a token claim with any other wildcard. Grants take prefixes |
| Peer area | A declared prefix whose next segment is a peer's endpoint id, such as `live/{peer}`, where each peer publishes only at its spot (`PeerArea`). `rooms/{group}/{peer}` gives each group its own peer area, such as `rooms/<room id>`. See [Paths and tickets](../concepts/paths.md#peer-areas-and-spots) |
| Peer group | A member list on a group's peer area, on one node. While it lives, only its members publish there. Not a MoQ group. See [Peer groups](../concepts/peer-groups.md) |
| Player | Decodes a subscribed broadcast, picks a rendition, and keeps audio and video in step |
| Policy | What decides which peers may connect, and with which grant. See [Access control](../concepts/access.md) |
| Prefix | A path that covers itself and every path beneath it, as a grant names what a peer may read or publish. The empty prefix covers every path |
| Principal | A key whose capability chains a verifier trusts, such as a team key that a media relay names with `--rcan-principal` |
| Public area | The `--auth-public-*` prefixes of a private media relay, which sessions without a token get |
| Publication | A broadcast that a node publishes at a path, with its audience, and the handle that `Node::publish` returns (`Publication<B>`). It stays published while a clone of the handle lives. See [Paths and tickets](../concepts/paths.md#the-handle) |
| Pull | A media relay fetching a broadcast from its publisher, because a session named its ticket |
| Relay link | A node's open session with a media relay, from `Node::attach_relay` |
| Rendition | One encoding of a video source, at one size and bitrate, carried on its own track |
| Reserved prefix | A declared prefix in which no peer has a spot, so no peer publishes there (`PeerAreas::with_reserved`) |
| Route | A way to reach a broadcast: a session or relay link that announces its path |
| Route table | A node's map from paths to routes, fed by every session and relay link |
| Rung | A rendition's place in the ladder, as in "one rung down". Say "rendition" for the rendition itself |
| Serving link | The session or relay link that serves a subscription now, from `Subscription::serving_link()` |
| Session | A MoQ connection with one peer: another node, or a media relay that dialed in to pull. See [Nodes, sessions and routes](../advanced/nodes.md#sessions) |
| Session grant | A peer's grant on one session: the policy's grant plus claims and peer group membership, cut to the peer's spots in the peer areas |
| Simulcast | Encoding one source as several renditions at once, which makes a ladder |
| Spot | A peer's place in a peer area, `<area>/<its id>`, such as `live/<id>` or `rooms/<room id>/<id>`, and every path beneath it. A client without an endpoint id has none |
| Ticket | A string that names a broadcast (`BroadcastTicket`) or a room (`RoomTicket`). A call ticket is a broadcast ticket. See [Paths and tickets](../concepts/paths.md#broadcast-tickets) |
| Track | One stream inside a broadcast: a rendition, the audio, or data |
| Trusted media relay | A media relay the node trusts to keep each publisher to its own spot under the prefixes it names with `MediaRelayConfig::with_trusted_prefix`, and under `live` by default. It serves reads with a publisher there, and sees the publications of peer groups under the roots it names. See [Peer groups](../concepts/peer-groups.md#trusted-media-relays) |
| Ungrouped peer area | A peer area that every peer shares, declared as `<prefix>/{peer}`, such as `live`. A group's peer area comes instead from a per-group declaration `<prefix>/{group}/{peer}`. See [Paths and tickets](../concepts/paths.md#peer-areas-and-spots) |
| Unidentified client | A client of a media relay known only by the token it presents, such as a browser. See [Access](relay.md#access) |
| Via | Which carriers may serve a `Node::subscribe`: the publisher's sessions and trusted media relays (`Via::Any`), its sessions only (`Via::Direct`), or only media relays trusted for the path (`Via::Relays`). See [Nodes, sessions and routes](../advanced/nodes.md#reading-and-via) |
| Viewer | A person or program that watches a broadcast. "Subscriber" is the node-level role, and "reader" reads a data track |
