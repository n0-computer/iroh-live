# Use tokens

A token lets a peer prove rights that its endpoint id alone does not give. A
node verifies it with a `Verify` policy, and a media relay with `--auth-key`
or `--rcan-principal`.
[Access control](../concepts/access.md) explains where tokens fit.

## In short

```sh
cargo run -p iroh-live-relay -- --auth-key keys.jwk   # a private media relay for JWT holders
```

```rust,no_run
# use iroh::EndpointId;
# use iroh_live::{Node, RelayConfig};
# fn run(node: &Node, relay: EndpointId, token: &str) -> Result<(), Box<dyn std::error::Error>> {
// Presents the token to the media relay on every dial.
let link = node.attach_relay(RelayConfig::iroh(relay).with_token(token.parse()?))?;
# drop(link);
# Ok(())
# }
```

## Verify tokens on a node

`Verify` lets a token decide. With a token, the verifier decides, and a token
it rejects is a rejection. Without a token, the fallback decides, which is
`Closed` by default. The node dials with no token, so a node that dials needs
a fallback that admits the peers it dials.

A JWT from moq-relay's issuer, with the `jwt` feature:

```rust,ignore
use iroh_live::node::{Grant, policy::{JwtVerifier, Open, Verify}};

let keys: moq_auth::KeySet = /* the issuer's public keys */;
let policy = Verify::new(JwtVerifier::new(keys))
    .with_fallback(Open(Grant::subscribe_only()));
```

The claims' prefixes become the grant, and the `exp` claim its expiry. A JWT
is a bearer token: anyone who holds it may use it.

Each prefix covers its path and every path beneath it. moq-auth writes a
prefix as the pattern `foo/**`, and reads `foo/**` and `foo` alike, so a
claim that names a bare path grants its whole subtree. A claim with any other
wildcard, such as `*/cam`, is refused, and its token must be issued again.

## Delegate with rcan

An rcan chain is bound to a key. A *principal*, such as an account key,
issues a capability to a key, and each holder may delegate it on, the same
or narrower, up to eight links. The chain grants what all its links grant
together, so a later link that names more grants no more. The last link
must name the endpoint id of the peer that presents it, so a stolen chain is
useless without that peer's key. With the `rcan` feature, on by default, the node that
shares `spaces/alice` verifies chains from alice's account key:

```rust,ignore
use iroh_live::node::{Grant, policy::{Open, RcanVerifier, Verify}};

let verifier = RcanVerifier::new(alice_account.public().as_verifying_key())
    .with_root("spaces/alice".parse()?);
let policy = Verify::new(verifier).with_fallback(Open(Grant::subscribe_only()));
```

A chain carries its capability in the resource form: verbs over resources
named by path. The moq path `P` is the resource `moq/P/`, where `moq` is the
mount. `read` lets the holder subscribe under `P`, `write` publish under it,
and `read` together with `use` have a media relay pull a ticket under it. A
resource without the trailing `/`, such as `moq/live/alice`, names a single
key and grants nothing on a moq node, and grants over other resources are
ignored. Any tool that writes this form can mint chains a node accepts.
[Capability chains](../internals/auth-explained.md#capability-chains) has
the byte layout.

`Chain` builds and reads chains, and `MoqCapability` names what a link
grants, with absolute prefixes. `Chain::issue` makes the first link.
`Chain::delegate` adds one from the key the last link names that passes on
the chain's whole grant, and `Chain::delegate_narrowed` one that grants
less, which fails with `ChainError::Wider` for a grant wider than the
chain's. `Chain::expires` says when to sign the next device link:

```rust,ignore
use std::time::{Duration, SystemTime};

use iroh_live::node::policy::{Chain, DEFAULT_MOUNT, MoqCapability};

let member = MoqCapability::new().with_subscribe(iroh_live::moq_net::Prefix::all());
let now = SystemTime::now();
let to_alice = Chain::issue(
    team.as_signing_key(),
    alice.public().as_verifying_key(),
    &member,
    DEFAULT_MOUNT,
    now + Duration::from_secs(30 * 24 * 3600),
);
let to_camera = to_alice.delegate(
    alice.as_signing_key(),
    camera_id.as_verifying_key(),
    now + Duration::from_secs(8 * 3600),
)?;
let token: String = to_camera.to_token();
// A token parses back into a chain, or fails with a `ChainError`.
let parsed: Chain = token.parse()?;
```

A token is `rcan2:` followed by the lowercase base32 of the chain's binary
form, `Chain::to_bytes`. Both forms hold the same links. Chains in the
`rcan1:` format of earlier versions are refused and must be issued again.

The device presents the encoded chain with `ConnectOptions::with_token` when it
dials. [`iroh-live-node/examples/delegated_publisher.rs`](../../iroh-live-node/examples/delegated_publisher.rs)
issues, delegates and presents a chain, with both sides in one process:

```sh
cargo run -p iroh-live-node --example delegated_publisher
```

## Tokens for a relay link

A relay link presents its tokens on every dial, the first as the connection
credential. A JWT and an rcan chain travel the same way. `RelayLink::tokens().set`
replaces them on a live link, before the old ones expire:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, RelayConfig};

fn attach_with_token(
    node: &Node,
    relay: EndpointId,
    token: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let link = node.attach_relay(RelayConfig::iroh(relay).with_token(token.parse()?))?;
    // Later, with a fresh token:
    link.tokens().set(vec![token.parse()?]);
    Ok(())
}
```

A `Chain` converts into a `Token` with `Token::from(chain)`, or `chain.into()`
where a `Token` is expected. A chain needs an `iroh://` relay link, and a node
bound with the key its last link names, through
`EndpointConfig::with_secret_key`. An `https://` link reaches the media relay
as a browser does, and browsers present JWTs only.

When the media relay refuses the token, an `iroh://` link reports
`RelayStatus::Refused(Refusal::Unauthorized)`, or `Refusal::Expired` for an
expired one, and keeps redialing with backoff. Set a fresh token to get back
in.

## Tokens in a ticket

A `BroadcastTicket` can name a media relay and carry a token for its viewers.
`Node::subscribe_ticket` then attaches a link to that media relay, presents
the token, and reads the broadcast there. The link detaches when the
subscription drops, and a refused or expired token fails the subscribe with
`Error::RelayRefused`:

```rust,no_run
# use iroh::EndpointId;
# use iroh_live::{BroadcastTicket, Node, Token};
# async fn run(node: Node, ticket: BroadcastTicket, relay: EndpointId, token: Token)
# -> Result<(), Box<dyn std::error::Error>> {
// The publisher's side: share this string.
let shared = ticket.with_relay(relay).with_token(token).to_string();
// The viewer's side.
let subscription = node.subscribe_ticket(&shared.parse()?).await?;
# drop(subscription);
# Ok(())
# }
```

Anyone who has such a ticket can present its token, so give the token a
short lifetime and only the right to read that one path. A JWT that only
reads lets the media relay serve what the publisher pushed. A chain with
`use`, or any token that reads on a media relay with `--open-pulls`,
can also make the media relay pull. An rcan chain names the key that
presents it, so a ticket with a chain works for one viewer only. `Debug`
shows only the token's length, and `ticket.without_token()` gives a
ticket to log or to put in a browser link. `irl publish --relay <ID>
--viewer-token-file <PATH>` prints such a ticket.

A ticket without a media relay can carry a token too. `subscribe_ticket` then
presents it to the publisher when it dials, and a publisher that verifies no
tokens ignores it. A publisher that admits only viewers with a token uses
`Verify` with the `Closed` fallback, and a viewer without one fails with
`Error::Refused`:

```rust,ignore
use iroh_live::node::{NodeConfig, policy::{Closed, RcanVerifier, Verify}};

let verifier = RcanVerifier::new(account.public().as_verifying_key());
let config = NodeConfig::default().with_policy(Verify::new(verifier).with_fallback(Closed));
// Share `publication.ticket().with_token(token)`, with a chain to the viewer.
```

A session presents only the token it opened with. If the viewer already has
a session with the publisher that did not present the ticket's token, the
node dials a new one that does, and it replaces the old session.

## On the media relay

A media relay with `--auth-key` or `--rcan-principal` is private. A session
with a valid token gets what the token grants, and one without a token gets
only the `--auth-public*` prefixes, or nothing. See
[Run a media relay](../guides/run-relay.md#choose-an-access-mode) and the
[media relay's access rules](../reference/relay.md#access).

- **JWTs** are for browsers. iroh clients may present them too, but a JWT
  is a bearer token that works for whoever holds it. Prefer chains for iroh
  clients, and use one key per media relay. The media relay verifies JWTs
  with `--auth-key`.
- **rcan chains** work for iroh clients only. The media relay accepts a chain
  whose first link a `--rcan-principal` key issued, and whose last link
  names the client's endpoint id. A client may also sign one more link to
  the media relay's endpoint id, which only that media relay accepts. With
  `KEY@ROOT`, the chain's grant is limited to that root. Its resources are
  under `moq/`, and the media relay ignores grants on other resources.
- A token grants what it states. `--auth-own-paths tokens` also lets token
  holders publish at their own paths, `live/<id>/...` and `rooms/<id>/...`,
  so one membership token with `--subscribe ''` serves every member. It
  applies only to a JWT rooted at `/` and to a principal without a root.
- Pulling a ticket is a right of its own, since it makes the media relay
  dial a publisher the client names. A chain needs `read` and `use` on the
  ticket's path, which `irl rcan mint --pull` grants. A JWT pulls only on a
  media relay with `--open-pulls`, and then wherever it reads.
- A token must expire, and so must every link of a chain. A token valid for
  longer than `--max-token-lifetime`, 30 days by default, is refused.
  `--max-token-lifetime never` accepts any lifetime, and tokens that never
  expire.
- A chain cannot be withdrawn before it expires, except by listing one of its
  links in the media relay's `--rcan-revoked` file. `irl rcan revoke` prints
  the line.

With `irl`, keys and chains come from the command line. `irl key <NAME>`
prints the public key of a stored key and makes the key on first use. Keys
live in `<config dir>/iroh-live/secret_keys/`, readable by this user only.
The operator keeps the principal key, and each member and device has its
own:

```sh
# On the operator's machine: the principal. The media relay gets its public key.
irl key team
iroh-live-relay --rcan-principal <TEAM_KEY> --auth-own-paths tokens

# On alice's machine and on her camera: their keys.
irl key alice
irl key cam

# The operator issues membership to alice for 30 days.
irl rcan mint --key team --to <ALICE_KEY> --subscribe '' --ttl 30d --out alice.chain

# Alice delegates it to her camera for 8 hours.
irl rcan delegate alice.chain --key alice --to <CAM_KEY> --ttl 8h --out cam.chain

# The links, and what a media relay with this principal grants the camera.
irl rcan inspect cam.chain --principal <TEAM_KEY>

# Should the camera's link leak: the line for the --rcan-revoked file.
irl rcan revoke cam.chain --link 2

# The camera publishes with its key and the chain.
irl publish --key cam --relay <RELAY_ENDPOINT_ID> --relay-token-file cam.chain
```

A JWT works the same way from `irl`: `--relay-token-file publisher.jwt`, or
the `IRL_RELAY_TOKEN` environment variable. Avoid `--relay-token <TOKEN>`,
since other users of the machine can read a command line.

In a browser, append the token to the viewer's address as a fragment, which
the browser never sends to a server:

```text
http://relay.example:4443/?name=<TICKET>#jwt=<TOKEN>
```

The viewer removes the token from the address bar, and sends it only to the
media relay that served the page. `?jwt=` still works, but it reaches the
server and its logs, so do not use it in links you share.

## Where to go next

- The [`policy` API docs](https://iroh.live/api/iroh_live_node/policy/index.html) list the verifiers and their limits.
- [Control access](control-access.md) has the policies without tokens.
