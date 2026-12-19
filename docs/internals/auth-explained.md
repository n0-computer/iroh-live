# Who may read what: authorization and audiences in iroh-live

A node in iroh-live accepts QUIC connections from anyone who knows its
endpoint id. Each connection carries a MoQ session, and over that session the
peer can do two things. It can subscribe to broadcasts this node publishes,
and it can announce broadcasts of its own into this node's route table. So
every node has to answer the same questions for every session: who is this,
what may it read, and what may it write?

This page follows one session from the dial to the close. On the way it
shows where each piece of `moq-ext-access` fits, what moq-net enforces, and
where `Audience` comes in. The
[`policy` API docs](https://iroh.live/api/iroh_live_node/policy/index.html)
list every policy, default and limit, and
[Control access](../advanced/control-access.md) has recipes. This page
explains why the pieces have their shape.

## Identity comes for free

Every iroh endpoint has an ed25519 key pair, and its endpoint id is the public
key. When a peer connects, the TLS handshake proves that the peer holds the
secret key of the id it claims. A node therefore always knows who is on the
other end, before it reads a single MoQ message. A policy receives that id as
`PeerRequest::peer`, and it can rely on it.

Nothing else in the request is authentic. The path the peer asks for and the
query parameters of that path are what the peer chose to send. A token is
authentic only if it carries a signature that a verifier checks.

Browsers are the exception. A browser has no iroh key, so it cannot dial a
node. It connects over WebTransport to `iroh-live-relay`, which accepts it
with moq-relay's own server. There, a browser is anonymous unless it presents
a JWT. [Media relays and browsers](#media-relays-and-browsers) covers that door.

## Two questions, two parts

Access control is split along two questions, and each has one owner.

```text
                 who may connect, and with what rights?
  peer ------->  Policy::decide --> Grant { subscribe, publish, expires }
                                         |
                                         v
  publication -> Audience ------>  what this link sees of that publication
                 what does this publication show, and to whom?
```

The **policy** answers per session. It sees the peer and its request, and it
returns a grant: the paths the peer may subscribe to, and the paths it may
publish. The node configures one policy, in `NodeConfig::with_policy`.

The **audience** answers per publication. Whoever publishes a broadcast picks
who sees it. That choice narrows the grant further. It never widens it.

### The policy and its grant

A policy is a trait with one required method, which is async:

```rust,ignore
pub trait Policy<P: PeerId>: fmt::Debug + Send + Sync + 'static {
    fn decide(&self, request: &PeerRequest<P>) -> impl Future<Output = Decision> + Send;
}

pub type Decision = Result<Grant, Rejection>;

pub struct Grant {
    pub subscribe: Prefixes,
    pub publish: Prefixes,
    pub expires: Option<SystemTime>,
}
```

A `Grant` has the same shape as a moq-auth grant, so a token means the same
thing to a node and to a media relay. Each half is a set of moq path
prefixes: a prefix covers its own path and every path beneath it, and the
empty prefix covers every path. A prefix holds no wildcard. Prefixes are an
allow-list. There is no way to write "everything except this path".

The two halves of a grant do different jobs:

- `subscribe` is a ceiling on what the peer may read from this node.
- `publish` decides which paths the peer may announce into this node. In
  practice it is a naming rule: it says which peer may be the source of a
  path.

A grant's `expires` says when it ends. When the expiry passes, the node
asks the policy again. A union of two grants ends at the earlier expiry. A `Rejection` closes the session. Its code goes
to the peer, and its reason stays in the local log.

The crate ships a few building blocks. `Open(grant)` admits everyone with one
grant, and `Closed` rejects everyone. `from_fn` wraps a synchronous closure,
and `.filter(predicate)` narrows any policy by a predicate. `Queue` hands
each decision to the application, and `Verify` hands it to a token verifier.
A node without a policy uses `Open(Grant::subscribe_only())`: every peer may
read, and no peer may publish.

### The audience of a publication

The publish builder's `.audience(..)` takes one of three audiences:

```rust,ignore
pub enum Audience<P: PeerId> {
    /// Every session whose grant covers the path, media relays included.
    Granted,
    /// These peers. Never offered to media relays.
    Peers(BTreeSet<P>),
    /// The members of a peer group, as the node's registry holds them.
    PeerGroup(PeerGroupId),
}
```

`Granted` hands the decision back to the grant. Every session whose subscribe
prefixes cover the path sees the publication. That includes the media relays the
node is attached to.

`Peers` names a set of endpoint ids. Only sessions with those peers see the
publication, and only if their grant also covers the path. The publisher
changes the set with `Publication::set_audience`. A `Peers`
publication never goes to a media relay, even if the media relay's id is in the set.
`PeerGroup`, from `PeerGroup::publish`, works like `Peers` over the peer
group's member list, and goes to a media relay only if it is attached as
trusted, see [Peer groups](../concepts/peer-groups.md#trusted-media-relays).

The whole check is one function in `moq-ext-access`, `visible_paths`. It keeps
a publication on a link when the link's grant covers the path and the
audience includes the link's role. A peer group's audience reaches it as
the `Peers` set of its members:

```rust,ignore
match (audience, role) {
    (ResolvedAudience::Granted, _) => true,
    (ResolvedAudience::Peers(peers), LinkRole::Direct(peer)) => peers.contains(*peer),
    (ResolvedAudience::Peers(_), LinkRole::MediaRelay) => false,
}
```

## The life of a session

Here is what happens when Bob's node dials Alice's node and the session runs
for a while. Alice runs `NodeConfig::default()`: the default policy
`Open(Grant::subscribe_only())` lets every peer read and publish nothing.
Alice reads Bob's camera, so her read claims `live/<bob>/cam` for Bob, which
adds that path to what he may publish while she reads it.

```text
 Bob                          Alice's node                       Alice's policy
  |                                |                                    |
  |-- QUIC + TLS ----------------->| remote_id() = bob (authenticated)  |
  |-- MoQ SETUP (path, token?) --->| within HANDSHAKE_TIMEOUT           |
  |                                |-- decide(PeerRequest, Connect) --->|
  |                                |      within decide_timeout (10 s)  |
  |                                |<-- Ok(Grant{.., expires}) ---------|
  |                                | authorize(link grant) before SETUP ok
  |<-- SETUP ok -------------------|                                    |
  |<-- ANNOUNCE live/alice/studio -| only paths in the link grant       |
  |-- ANNOUNCE live/bob/cam ------>| in publish: enters the route table |
  |-- ANNOUNCE live/carol/cam ---->| outside publish: withheld          |
  |-- SUBSCRIBE live/alice/call -->| not in the link grant              |
  |<-- refused: Unauthorized ------|                                    |
  |                                |                                    |
  |          Alice rings Bob: the audience of live/alice/call gains bob |
  |<-- ANNOUNCE live/alice/call ---| re-authorized, no policy call      |
  |                                |                                    |
  |          the grant expires                                          |
  |                                | lapse: nothing until decided       |
  |                                |-- decide(PeerRequest, Reauthorize)>|
  |                                |<-- Ok(new) or Err(rejection) ------|
  |<-- close(code) on a rejection -|                                    |
```

### Accept or dial

On accept, the node waits up to `HANDSHAKE_TIMEOUT` for the peer's MoQ SETUP.
It turns the SETUP into a `SessionRequest` with the requested path and the
token, if the peer sent one. Then it asks the policy, with
`Event::Connect`.

On dial, the node asks its own policy *before* it opens the connection. The
request then holds the path this node is about to send, its `direction()` is
`Direction::Dialed`, and there is no token. A node can thus refuse to dial a
peer, and the dial fails with `Error::Rejected`. The policy also decides what
the dialed peer may read and publish on that session, as it does for an
accepted one.

Each session is decided on its own. A peer with two sessions has two
decided grants, and a token counts only for the session that presented it.

### The decide timeout

The node gives the policy the timeout `NodeConfig::with_decide_timeout` sets,
10 seconds by default, through `decide_within`. A first decision that takes longer
rejects the session with `moq_net::Error::Timeout`. The node drops the
policy's future at that point, so a policy must tolerate cancellation at any
await.

### The grant goes to moq-net

moq-net has its own authorization layer, an `auth::Handle` per session. The
node calls `Handle::authorize` with a moq grant before it completes the
handshake. So the very first announcements to the peer already keep to the
grant.

The node does not pass the policy's grant through as it is. It first adds
what the node itself grants and cuts the result to the peer's spots, which
gives the *session grant* (below). From that it computes the *link grant*, `State::link_grant`,
which is what moq enforces:

- **subscribe:** the paths of this node's own publications that the session
  grant covers and whose audience includes the link, each as a prefix. A
  prefix also covers the paths beneath it, so a visible publication with a
  hidden publication beneath it is left out of the link grant.
- **publish:** the session grant's publish prefixes.

moq-net then enforces the link grant on the session, whether or not the peer's
protocol version speaks AUTH:

- Announcements to the peer cover only paths in the subscribe half.
- A subscribe request outside the subscribe half is refused.
- An announcement from the peer outside the publish half is held back from
  the route table.
- A narrower link grant ends what falls outside at once with `Unauthorized`.
  Announcements retract, subscriptions reset, and broadcasts the peer
  published abort. A wider one brings back what the old one held back.

moq bounds the link grant. It refuses an AUTH_OK larger than 64 KiB, so a link
that may see publications whose paths add up to more than that cannot be
granted them one by one.

### The session grant

These inputs make up what a session may do at any moment:

```text
session grant = cut(policy's grant
                    + the peer's claimed paths
                    + its peer groups: publish <root>/<peer>, subscribe <root>)
                minus every live peer group's root the peer is not a member of
link grant    = publish:   session grant's publish
                subscribe: { path of each own publication
                             | session grant's subscribe covers path
                             and the audience includes this link }
```

Claims add only to the publish half, and only to a decision the policy
stands behind now: a lapsed, rejected or missing decision grants nothing,
claims included. The cut is described under
[peer areas](#peer-areas-and-impersonation). The node serves only its own
publications, so the subscribe half never lists a route it learned from
another link.

A node can hold several sessions with one peer, after a simultaneous dial or
a dial that races the peer's own. Each gets the peer's full grant. moq-lite-07
announcements carry the publisher's identity, so two sessions announcing the
same paths give moq two routes to one broadcast, and it moves readers between
them without ending it.

The node recomputes the link grant of every link whenever one of its inputs
changes:

- a publication is added or removed,
- an audience changes, or its `Peers` set or peer group's members change,
- a claim is added or released,
- a decision is applied, or a grant lapses.

All of this runs synchronously under the node's state lock, and none of it
calls the policy. moq skips a grant equal to the last one, so a change that
leaves a link grant alone costs its session nothing. The cost is links times
publications per change, which is fine at tens of each.

### Re-decision

The node asks the policy again, with `Event::Reauthorize`, in two cases. The
first is when a decided grant reaches its `expires`. The second is when the
application calls `Node::reauthorize(peer)` or `Node::reauthorize_all()`,
because state the policy reads has changed. The node cannot see that state,
so it has to be told.

At expiry, the session *lapses* first. It may do nothing, not even publish
at its claims, until the new decision arrives, so a slow policy
cannot keep an expired token alive. The new grant replaces the old one. A rejection takes the rights at once and
closes the session with the rejection's code.

Two answers are not a rejection when the node asks again: `Timeout` and
`TooManyRequests`. They mean the policy could not decide now. The session
keeps its grant, and the node retries with a backoff from 500 ms to
30 s. At most 16 re-decisions run at once across the node. One session never
has two running, and a trigger that arrives meanwhile queues one more.

`reauthorize` has one more effect that matters later. It bumps a node-wide
counter. Any session, of any peer, whose first decision was still running
when the counter moved registers with nothing and is decided again. That
way no session keeps rights from before the call.

## Peer areas and impersonation

The publish half of a grant matters more than it looks. moq moves a reader
between routes that claim the same broadcast instance. A peer that may
announce another publisher's path could therefore take over that publisher's
readers. iroh-live prevents that with *peer areas*, in which a path names its
publisher.

A peer area is declared as a pattern. `live/{peer}` makes `live/<id>` and
everything beneath it the *spot* of the peer `<id>`. `rooms/{group}/{peer}`
gives each group its own peer area: every `rooms/<room id>` is one, with the
spots `rooms/<room id>/<id>`. A reserved prefix is a declared prefix in
which no peer has a spot. `PeerAreas` holds a node's declarations, which
never overlap, and the media relay holds the same type. A node declares
`live/{peer}`, and a node that runs rooms adds `rooms/{group}/{peer}`.

The node cuts every session grant to the peer areas: the policy's grant,
claims and peer group membership together. Each publish prefix `p` of a
grant held by the peer `h` is read against the declarations:

- `p` above a peer area or a reserved prefix, such as `""` above `live`, or
  `rooms` above every room: the decision is refused, and the session with
  it. The node checks this when it decides, so the cut itself never meets
  such a prefix.
- `p` at an area's root, such as `live` or `rooms/abc`: "publish here as
  yourself", which keeps `h`'s spot, `live/<h>` or `rooms/abc/<h>`. A client
  without an endpoint id has no spot and keeps nothing there.
- `p` inside `h`'s spot stays as it is, and `p` in another peer's spot, in a
  reserved prefix or in no spot keeps nothing.
- `p` outside every peer area, such as `studio`, stays as granted.

Where a peer group lives, membership decides instead of the grant: the node
adds each member's spot in it, and drops every prefix under the group's
root from a peer outside the group, whatever the policy or a claim grants.

So Bob can announce `live/<bob>/cam`, but an announcement of
`live/<carol>/cam` from Bob never enters Alice's route table, whatever
Alice's policy grants. A policy that grants the area's root, `live`, lets
each admitted peer publish at its spot.

Reads keep impersonation out too. A read with a publisher, the owner of the
spot or the peer that `.from` or a ticket names, takes only the publisher's
own sessions and the media relays the node trusts for the path. A
`Via::Direct` read sends every request over a session with the publisher,
never through the route table, and checks that the peer's grant lets it
publish the path. Every read under a peer group's root, `Room::subscribe`
included, does the same over a member's session or that of a media relay
trusted for the root, and only for a member's path. An identity is claimed text
that anyone granted a path can copy, so the table alone cannot tell the
peer's broadcast from a copy.

### Claims

A node adds no paths of its own to what the policy grants, so with the
default `Open(Grant::subscribe_only())` a publisher could announce nothing to
it. A subscribe that may dial the publisher takes a *claim* instead. Before it
subscribes, the node adds the path as a prefix to the publish half, covering
the path and every path beneath it, on every session with the publisher, for
as long as the subscription holds it. When the last claim on a path drops,
the grant narrows again, and moq ends what local readers read there.

A claim must not let one peer stand in for another, so the node takes one
only in the publisher's own spot, in any peer area, or outside every peer
area, and never above one. `State::claim_path` checks this itself. The cut
applies to claims too, so a reserved prefix stays closed to them, and a
live peer group's root to peers outside the group. A node accepts at most 64 claimed
paths, and 16 KiB of them, per peer, and refuses a read past that with
`NotGranted`. A claim holds from before the read dials until the
subscription ends, so it also lets the publisher in while a read waits for
a path the publisher has not announced yet, as a call service's reads do.

## Tokens

The endpoint id says *who* a peer is. A token can say *what someone else
allowed it to do*. `Verify` turns a `TokenVerifier` into a policy:

```rust,ignore
pub trait TokenVerifier<P: PeerId>: fmt::Debug + Send + Sync + 'static {
    fn verify(&self, token: &str, request: &PeerRequest<P>) -> Decision;
}

let policy = Verify::new(verifier).with_fallback(Open(Grant::subscribe_only()));
```

With a token, the verifier decides, and a token it rejects is a rejection. It
never falls through to the fallback, so a forged token gains nothing.
Without a token, the fallback decides. The default fallback is `Closed`,
which makes the token required. One case does fall through: on a
re-decision, a token rejected with `Expired` hands the session to the
fallback. A session whose token expires thus narrows to the fallback's
rights instead of closing.

A node dials with no token, so the fallback decides every dial. Under
`Closed` the node can dial nobody.

Two verifiers ship behind features:

| | `JwtVerifier` (`jwt`) | `RcanVerifier` (`rcan`) |
|---|---|---|
| Token | a JWT, as moq-relay reads it | an `rcan2:` capability chain |
| Checked against | a moq-auth `KeySet` | a principal's ed25519 key and a root path |
| Grant | the claims' prefixes as absolute paths, whatever path was requested | what every link grants, on the moq paths under `moq/`, within the verifier's root |
| Expiry | the `exp` claim | one second after the last second the earliest link names |
| Bound to the peer | no: whoever holds it may use it | yes: the last link names the peer's endpoint id |

An rcan chain may have up to 8 links of at most 2 KiB each, and grants the
meet of its links: a later link that names more grants no more. The link
count and sizes are checked before any signature is verified. Each link's
signature is verified as it decodes, and the links' issuers and owners are
compared after that.

### Capability chains

A chain is a sequence of rcan delegations in rcan's format version 2, from
the principal's link to the holder's. Its binary form is a postcard
sequence: the link count as a varint, then each link's encoding as a varint
length and the bytes. Its token is `rcan2:` followed by the lowercase,
unpadded base32 of the binary form.

Each link carries its capability in the resource form, which grants verbs
over byte ranges of resource names:

```text
capability = version:u8 (= 1) || admin:u8 || varint(n) || n * boundary
boundary   = varint(len) || at[len] || verbs:u8
verbs      = read 1, list 2, write 4, destroy 8, use 16, configure 32
```

A boundary says that from the key `at` up to the next boundary the holder
has `verbs`. Keys strictly increase, two neighbours never have the same
verbs, the first boundary grants something, and there are at most 64
boundaries of at most 512 bytes each. Unknown bits and another version are
refused. In the text form, `read,write:moq/live/` grants `read` and `write`
over every key that starts with `moq/live/`, `read:moq/live/alice` over that
single key, and `all:*` every verb over every key.

A moq node reads the resources under `moq/`. The moq path `P` is the
resource `moq/P/`, and the empty path the resource `moq/`:

| Verbs on `moq/P/` | The holder may |
|---|---|
| `read` | subscribe under `P` |
| `write` | publish under `P` |
| `read` and `use` | have a node pull a ticket under `P` |

A range that holds the whole subtree of `moq/P/` grants `P`. A resource
without the trailing `/` names one key, and grants nothing on a moq node.
Neither do a range that is no whole subtree, other verbs, or the admin byte,
so a chain may carry grants for other services alongside.

### How a token travels

`ConnectOpts::with_token` goes in the MoQ SETUP of moq-lite-07, the only version
iroh peers speak, as an out-of-band token. Clients outside iroh on older
versions, which have no token field in their SETUP, put it in the setup path
as `?jwt=` or `?token=` instead.
`SessionRequest::token` reads the SETUP token first, then the `jwt` query
parameter, then `token`. A SETUP token counts only if it is out-of-band and
valid UTF-8. A session presents one token, so a SETUP token and a query token
that differ, or two different query tokens, are an unusable credential,
which `Verify` refuses.

A token is a secret, so the code keeps it out of logs. The `Debug` output of
`SessionRequest` prints the query keys and `<redacted>` for the token, never a
value. The media relay logs the request path without its query.

## Interactive admission with `Queue`

Some decisions belong to a person, such as "Bob wants to connect, allow?".
A `Queue` is a policy that puts each request into a bounded channel. The
application takes them with `next()` and answers each `Pending` with `admit`
or `reject`. Dropping a `Pending` rejects it.

A full queue rejects a new session at once with `TooManyRequests`, so a slow
application does not pile up waiting peers. A person often needs more than the
default 10 seconds, so raise `decide_timeout` with a queue. On a re-decision, a full
queue or a timeout keeps the session's grant, as described above.

## Where `Audience` comes in

Two library components narrow the audience today: calls with
`Audience::Peers`, and rooms with their peer group's audience. Everything
else in the libraries publishes with `Granted`, the default of
`Node::publish`.

### Calls

`CallService::new` publishes the node's call side at `live/<its id>/call` with
`Audience::Peers` over an empty set. Nobody sees it. `CallService::ring(peer)` adds
the peer to the set and dials it if no session exists:

```rust,ignore
let publication = node
    .publish(CALL)
    .audience(Audience::peers([]))
    .build_with(fill)?;

// ring, under the call service's lock:
if state.audience.insert(peer) {
    publication.set_audience(Audience::Peers(state.audience.clone()))?;
}
```

The new audience recomputes every link's link grant. The peer sees `live/<caller>/call` appear in its route table, and that
appearance *is* the ring. The peer answers by ringing back, and each side
subscribes to the other. A hang-up removes the peer from the set, and the
path disappears at once.

Both halves of access control are at work in a call. The caller's audience
decides who is offered the call side. The callee's policy decides whether
the caller's announcement enters its route table. A node takes a peer's
announcement only when it reads the path or its policy grants it, so while a
`CallService` runs, it reads `live/<peer id>/call` from every peer with a
session. The read goes over that session only, so it never dials. It claims
the path, and the paths beneath it, waits until the peer announces it, and
ends with the session or the service. A node in the media relay role runs no
such reads, so it is never rung.

### Rooms

A room is a gossip topic on a peer group. Its members announce themselves,
and the room sets the peer group's member list from the announcements.
`Room::publish(name)` places a broadcast at `rooms/<room id>/<me>/<name>`
through the room's `PeerGroup::publish`, so its audience is the peer group's
members. A member who joins sees every room publication, and a member who
leaves loses all of them. The peer group lets each member publish under
`rooms/<room id>/<its id>/`, so the rooms crate never touches the node's
policy.

A room ticket is a bearer secret. Anyone who holds it can join the gossip
topic, become a member, and so enter every member's audience.

### How it combines with the grant

The audience can only narrow. A peer in a `Peers` set whose grant does not
cover the path sees nothing. A `Granted` publication is exactly as visible as
the grants allow. So token-gated reading needs no audience at all: publish
with `Granted`, and let the policy's subscribe half decide.

### Media relays and narrowed audiences

A `Peers` publication never goes to a relay link, even if the media relay's
id is in the set. A media relay forwards what it carries to anyone it
admits. The publisher's set ends at the publisher's node, so offering the
publication to a media relay would hand it to strangers.

A node's relay links do not go through the policy at all. Their grant is
`Grant::everything()`, and the `LinkRole::MediaRelay` arm of `visible_paths` is the
only thing that keeps a publication off them. A relay link attached as
trusted also sees the node's peer group publications, for fan-out. A browser can reach a node only
through a media relay, so it never sees a `Peers` publication.

### Why not a policy instead?

A policy could also express a membership list: give each member a subscribe
prefix for the path, and call `Node::reauthorize` when the list changes. The
audience stays for three reasons. It is local: `CallService` and `Room` set it up
themselves, and need nothing from the application beyond a policy that admits
the peers to their spots. It keeps a publication off relay links, which bypass the policy
with a grant of everything. And an audience change takes effect at once,
under the state lock, where a re-decision runs the whole policy again for
every session with the peer. The cost is a second place where access is
decided, next to the policy.

## Media relays and browsers

A media relay appears in two roles.

**A node attached to a media relay.** `Node::attach_relay` opens a relay link
of `LinkKind::Relay`. Its grant is `Grant::everything()`, not a policy
decision. The media relay sees every `Granted` publication and no `Peers`
one, and peer group publications only when it is attached as trusted for
their root. The node accepts the media relay's announcements outside the
ungrouped peer areas and reserved prefixes it does not trust the relay for:
the relay is trusted for `live` by default and for the prefixes
`MediaRelayConfig::with_trusted_prefix` names, and its announcements in an
untrusted area never enter the route table. A read with a publisher takes a
media relay only where the node trusts it for the path, inside a peer area
only for a path in a spot (a spot's own path, such as `live/<id>`, included),
and in a live peer group only for a member's path. Attach as trusted only media relays that
keep each publisher to its own spot. The node presents tokens to the
media relay, added with `MediaRelayConfig::with_token`, on every dial. `MediaRelayLink::tokens()`
returns moq-net's `auth::Tokens`, whose `set` replaces them on the live link
before the old ones expire.

**`iroh-live-relay` itself.** It has two doors.

The media relay is open with `--auth-open`, private with any other
`--auth-*` or `--rcan-*` setting, and refuses to start without either. `Relay::bind` builds the media relay's
`Access` from the flags. It is the one owner of both doors' admission steps, the
key file and the token verifier.

- *iroh clients* come in through the media relay's iroh session handler,
  which knows their endpoint id. On an open media relay it decides each
  session in open mode: read the whole media relay, and publish at its
  spots in the relay's ungrouped peer areas, `live/<id>/` by default. The
  own-paths setting of a private media relay adds those spots to the
  publish half. The relay declares `live/{peer}`, `rooms/{group}/{peer}` and
  each `--peer-area`, refuses a grant that publishes above one, and cuts
  every other grant to the client's spots, as a node does. Under `rooms/` a
  client publishes only in a room its token names, see
  [Rooms](../reference/relay.md#rooms).
  On a private one the policy is a
  `Verify` over the media relay's token verifier, with the public prefixes
  as its fallback, or a refusal without them. An embedder's policy from
  `Access::set_iroh_policy` replaces the default one.
- When the key file changes, or the policy is replaced, the media relay decides every live iroh session again. A
  session the new decision refuses closes, and one whose grant changed gets
  a GOAWAY, so its relay link dials a new session while the old one serves.
- *Unidentified clients*, browsers and native moq clients, come in through
  moq-relay's server. The media relay decides them with the same admission steps as
  iroh clients, in one place: on an open media relay every session reads
  anything, and an unidentified one publishes under the prefix `anon/`,
  reduced to the dialed path. That keeps it out of `live/` and `rooms/`,
  whose paths name an iroh publisher. On a private media relay its JWT is
  verified with `--auth-key`, and without one it gets the public prefixes.
  An unidentified client has no spot, so it publishes in no peer area, and
  a token that publishes above one is refused.
- An unidentified client cannot present an rcan chain. A chain's last link must name the
  key that presents it, and only iroh's handshake proves which key a client
  holds. A browser reaches the media relay over WebTransport, with no client
  key, so a chain from a browser would be a bearer token with extra steps.

The [media relay's access reference](../reference/relay.md#access) lists what
each session gets, and how token lifetimes and sessions are bounded.

When a session names a broadcast ticket, the media relay *pulls* the
broadcast, but only if the session may. Pulling is a right of its own, since
it makes the media relay dial an endpoint the client chose. An iroh client's
chain, checked by a `Verify` with no fallback, has to grant `read` and `use`
on the ticket's path. A JWT has no pull right in its claims, so it never
pulls by itself. `--auth-open-pulls` lets any session pull that the media relay
admits to read the ticket's path, a JWT holder included. Without it, a
media relay with no `--rcan-principal` pulls nothing. The pull node runs with
`Open(Grant::nothing())`, so no publisher may announce anything by default.
Each pull's read claims the ticket's path, as any node's read with a
publisher does. The pull node holds the relay's peer areas, and pulls only a
ticket whose path lies in its peer's spot in an ungrouped peer area. A
ticket for another path fails with `NotOwner`.

## What isn't there yet

**Transit.** No node forwards. Every link serves the node's own
publications only, never a route learned from another link. That is what
lets the publish half act as a naming rule, and what keeps a `Peers`
publication at the first hop. Transit would need a rule for which paths a node may forward,
and something to carry an audience beyond the first hop. Options include
rcan capabilities to serve a path to a set, and end-to-end encryption.

**Revocation of rcan chains.** A chain stays valid until its earliest link
expires. Neither a list of revoked links nor revocation statements signed by
a link's issuer are read yet. Short-lived links and `--max-token-lifetime`
bound the damage meanwhile.

## Cheat sheet

Which type to use for each goal:

| To ... | Use |
|---|---|
| let every peer read, and publish only under its own id | the default, `NodeConfig::default()` |
| admit only known peers | `with_policy(Open(Grant::subscribe_only()).filter(..))`, plus `Node::reauthorize` when the set changes |
| ask a person before admitting | `Queue`, with a longer `decide_timeout` |
| require a token from moq-relay's issuer | `Verify::new(JwtVerifier::new(keys))` |
| delegate rights bound to a device key | `Verify::new(RcanVerifier::new(principal, root))` |
| let peers without a token in too | `.with_fallback(Open(..))` on the `Verify` |
| give rights that end at a set time | return a `Grant` with `with_expires(..)` |
| show a broadcast to every granted session, media relays included | `Audience::Granted` |
| show a broadcast to a few peers, and never to a media relay | `Audience::peers(set)` |
| show a broadcast to a peer group's members | `group.publish(name)`, experimental |
| change who sees a broadcast | `Publication::set_audience` |
| play a ticket under any policy | `Node::subscribe_ticket` |
| present a token when dialing | `ConnectOpts::with_token`, or `MediaRelayConfig::with_token` for a media relay |
