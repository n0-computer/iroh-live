# Glossary

These docs use each term below in one meaning only.

| Term | Meaning |
|---|---|
| Access mode | Whether a media relay is *open*, verifying no tokens, or *private*, admitting token holders and its public area. See [Access](relay.md#access) |
| Audience | Who sees one publication: every granted session (`Audience::Granted`, the default), a set of peers (`Audience::Peers`, or `.to_peers(..)` on the publish builder), or a peer group's members (`Audience::PeerGroup`, or `.to_peer_group(..)`). See [Access control](../concepts/access.md#audience) |
| Authorization | Deciding what a peer may read and publish: a policy returns a grant for each session |
| Bootstrap member | A member listed in a room ticket, through which a new member joins the room |
| Broadcast | A named set of tracks that one node publishes, such as a camera's video and audio. See [Broadcasts](../advanced/broadcasts.md) |
| Call ticket | A broadcast ticket for a peer's `call` path, as `irl call` prints it. See [Paths and tickets](../concepts/paths.md#broadcast-tickets) |
| Capability chain | An rcan chain: links from a principal to the key that holds it, each the same grant or a narrower one. A token for iroh clients. See [Use tokens](../advanced/tokens.md#delegate-with-rcan) |
| Catalog | The track that describes a broadcast's other tracks: codec, size, bitrate |
| Clamp | The last step of every grant on a node or media relay: inside the domain, publish is cut to the holder's own paths |
| Domain | The prefixes an ownership rule governs: inside them a peer publishes only its own paths, outside them the grant stands |
| Endpoint | iroh's QUIC socket with a key pair. One node runs on one endpoint |
| Endpoint id | The public key of an endpoint, which identifies a node. Not "node id" or "peer id". See [Nodes, sessions and routes](../advanced/nodes.md) |
| Grant | What a session may read and publish, as two sets of path prefixes, and until when |
| Group | A run of frames in one track that a reader can start at. A video group starts with a keyframe. A late reader skips to the newest group. Not a peer group |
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
| Own paths | The paths an ownership rule gives a peer, `live/<id>/...` by default |
| Ownership rule | Says, for the paths of its domain, which peer owns each one (`PathOwnership`). A node's path convention is its ownership rule. See [Paths and tickets](../concepts/paths.md) |
| Path | The name of a broadcast, such as `live/<endpoint id>/hello` |
| Path convention | Where a publisher's broadcast `name` goes (`PathConvention`). A node names its broadcasts with one, `LivePaths` (`live/<id>/<name>`) unless `NodeConfig::with_paths` sets another. See [Paths and tickets](../concepts/paths.md) |
| Pattern | A path with wildcards, `*` for one segment and `**` for the rest, as moq-auth writes token claims. iroh-live reads `foo/**` as the prefix `foo`, and refuses a token claim with any other wildcard. Grants take prefixes |
| Peer group | A member list bound to a path root, on one node. Not a MoQ group. See [Peer groups](../concepts/peer-groups.md) |
| Peer group roots | An ownership rule whose every `<prefix>/<group>` is a peer group root, where a member owns `<root>/<its id>` (`PeerGroupRoots`). A grant then reaches a root only where it names it. The media relay keeps `rooms/` this way |
| Player | Decodes a subscribed broadcast, picks a rendition, and keeps audio and video in step |
| Policy | What decides which peers may connect, and with which grant. See [Access control](../concepts/access.md) |
| Prefix | A path that covers itself and every path beneath it, as a grant names what a peer may read or publish. The empty prefix covers every path |
| Principal | A key whose capability chains a verifier trusts, such as a team key that a media relay names with `--rcan-principal` |
| Public area | The `--auth-public-*` prefixes of a private media relay, which sessions without a token get |
| Publication | A broadcast that a node publishes at a path, with its audience, and the handle that `Node::publish` returns (`Publication<B>`). It stays published while a clone of the handle lives. See [Paths and tickets](../concepts/paths.md#the-handle) |
| Pull | A media relay fetching a broadcast from its publisher, because a session named its ticket |
| Relay link | A node's open session with a media relay, from `Node::attach_relay` |
| Rendition | One encoding of a video source, at one size and bitrate, carried on its own track |
| Reserved | Part of a domain that no peer owns, so no peer publishes there (`Reserved`) |
| Route | A way to reach a broadcast: a session or relay link that announces its path |
| Route table | A node's map from paths to routes, fed by every session and relay link |
| Rung | A rendition's place in the ladder, as in "one rung down". Say "rendition" for the rendition itself |
| Serving link | The session or relay link that serves a subscription now, from `Subscription::serving_link()` |
| Session | A MoQ connection with one peer: another node, or a media relay that dialed in to pull. See [Nodes, sessions and routes](../advanced/nodes.md#sessions) |
| Session grant | A peer's grant on one session: the policy's grant plus ticket claims and peer group membership, after the clamp |
| Simulcast | Encoding one source as several renditions at once, which makes a ladder |
| Via | Which routes may serve a `Node::subscribe`: any, only the publisher's own sessions, or only attached media relays. See [Nodes, sessions and routes](../advanced/nodes.md#sources) |
| Ticket | A string that names a broadcast (`BroadcastTicket`) or a room (`RoomTicket`). A call ticket is a broadcast ticket. See [Paths and tickets](../concepts/paths.md#broadcast-tickets) |
| Ticket claim | A path, and every path beneath it, that `Node::subscribe_ticket` lets a ticket's publisher publish, while the subscription lives. See [Access control](../concepts/access.md) |
| Track | One stream inside a broadcast: a rendition, the audio, or data |
| Trusted media relay | A media relay attached with `MediaRelayConfig::with_trusted_root(root)`, which the node trusts to keep each publisher to its own paths under the peer group roots it names too. It serves reads of members' paths under those roots and sees the publications of peer groups there. See [Peer groups](../concepts/peer-groups.md#trusted-media-relays) |
| Unidentified client | A client of a media relay known only by the token it presents, such as a browser. See [Access](relay.md#access) |
| Viewer | A person or program that watches a broadcast. "Subscriber" is the node-level role, and "reader" reads a data track |
