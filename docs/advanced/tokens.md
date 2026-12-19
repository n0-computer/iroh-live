# Use tokens

A token lets a peer prove rights that its endpoint id alone does not give. A
JWT is a bearer token that works for whoever holds it, and an rcan chain is
bound to the key of the peer that presents it, so give JWTs to browsers and
chains to iroh nodes. [Access control](../concepts/access.md#tokens) explains
where tokens fit. A node verifies tokens with a `Verify` policy, and a media
relay with `--auth-key` or `--rcan-principal`.

## In short

```sh
cargo run -p iroh-live-relay -- --auth-key keys.jwk   # a private media relay for JWT holders
```

```rust,no_run
# use iroh::EndpointId;
# use iroh_live::{Node, MediaRelayConfig};
# fn run(node: &Node, relay: EndpointId, token: &str) -> Result<(), Box<dyn std::error::Error>> {
// Presents the token to the media relay on every dial.
let link = node.attach_relay(MediaRelayConfig::iroh(relay).with_token(token.parse()?))?;
# drop(link);
# Ok(())
# }
```

## Verify tokens on a node

`Verify` lets the verifier decide every peer that presents a token, and a
token it rejects is a rejection. A peer without a token gets the fallback's
decision, which is `Closed` by default. A node dials with no token, so a node
that dials needs a fallback that admits the peers it dials.

With the `jwt` feature, `JwtVerifier` checks JWTs from moq-relay's issuer:

```rust,ignore
use iroh_live::node::{Grant, policy::{JwtVerifier, Open, Verify}};

let keys: moq_auth::KeySet = /* the issuer's public keys */;
let policy = Verify::new(JwtVerifier::new(keys))
    .with_fallback(Open(Grant::subscribe_only()));
```

The claims' prefixes become the grant, and the `exp` claim its expiry. The
grant is what the token names, whatever path the peer dialed, and a token
that grants nothing at the dialed path is refused. To keep a peer to one
room, issue a token that names the room.

Each prefix covers its path and every path beneath it. moq-auth reads `foo`
and `foo/**` alike, and refuses a claim with any other wildcard, such as
`*/cam`, so issue that token again without it. moq-auth does not check the
`aud` claim either, so every node and media relay that shares a key accepts
the tokens issued for the others. Give each service its own key when their
tokens must not cross.

## Delegate with rcan

A *principal*, such as an account key, issues a capability to a key, and
each holder may delegate it on, the same or narrower, up to eight links. The
chain grants what all its links grant together, so a later link that names
more grants no more. With the `rcan` feature, on by default, the node that
shares `spaces/alice` verifies chains from alice's account key:

```rust,ignore
use iroh_live::node::{Grant, policy::{Open, RcanVerifier, Verify}};

let verifier = RcanVerifier::new(alice_account.public().as_verifying_key())
    .with_root("spaces/alice".parse()?);
let policy = Verify::new(verifier).with_fallback(Open(Grant::subscribe_only()));
```

A link grants verbs over resources named by path, and the moq path `P` is
the resource `moq/P/`. `read` lets the holder subscribe under `P`, `write`
publish under it, and `read` with `use` lets a media relay pull a ticket
under it. A resource without the trailing `/`, such as `moq/live/alice`,
grants nothing on a moq node, and a node ignores grants over other
resources. Any tool that writes this form can mint chains that a node
accepts, and [Capability chains](../internals/auth-explained.md#capability-chains)
has the byte layout.

`Chain::issue` makes the first link, and `Chain::delegate` adds one from the
key the last link names. A `MoqCapability` names what a link grants, with
absolute prefixes. `delegate` with `None` passes on the chain's whole grant,
and with a capability it grants that capability, or fails with
`ChainError::Wider` when the capability is wider than the chain's grant.
`Chain::expires` says when to sign the next device link:

```rust,ignore
use std::time::{Duration, SystemTime};

use iroh_live::node::policy::{Chain, MoqCapability};

let member = MoqCapability::new().with_subscribe(iroh_live::moq_net::Prefix::all());
let now = SystemTime::now();
let to_alice = Chain::issue(
    team.as_signing_key(),
    alice.public().as_verifying_key(),
    &member,
    now + Duration::from_secs(30 * 24 * 3600),
);
let to_camera = to_alice.delegate(
    alice.as_signing_key(),
    camera_id.as_verifying_key(),
    None,
    now + Duration::from_secs(8 * 3600),
)?;
let token: String = to_camera.to_token();
// A token parses back into a chain, or fails with a `ChainError`.
let parsed: Chain = token.parse()?;
```

The token is `rcan2:` followed by the lowercase base32 of `Chain::to_bytes`.
The device publishes at an exact path, since the path names alice's account
and not the device's endpoint id:

```rust,no_run
# use iroh_live::{Node, Publication, media::LocalBroadcast};
# fn run(device: &Node) -> Result<(), Box<dyn std::error::Error>> {
let cam: Publication<LocalBroadcast> = device.publish_at("spaces/alice/bob/cam").build()?;
# drop(cam);
# Ok(())
# }
```

The device presents the chain with `ConnectOpts::with_token` when it dials.
[`iroh-live-node/examples/delegated_publisher.rs`](../../iroh-live-node/examples/delegated_publisher.rs)
issues, delegates and presents a chain, with both sides in one process:

```sh
cargo run -p iroh-live-node --example delegated_publisher
```

## Tokens for a relay link

A relay link presents its tokens on every dial, the first as the connection
credential, and a JWT and an rcan chain travel the same way. A `Chain`
converts into a `Token` with `Token::from(chain)`, and the node must be bound
with the key the chain's last link names, through
`EndpointConfig::with_secret_key`.

A session keeps the token it opened with, so a new token takes effect on the
next dial. `MediaRelayLink::tokens().set` replaces the tokens on a live link.
Set them before the old ones expire: at expiry `iroh-live-relay` asks the
link to reconnect, and the link dials with the new token without a refusal.

```rust,no_run
use iroh::EndpointId;
use iroh_live::{Node, MediaRelayConfig};

fn attach_with_token(
    node: &Node,
    relay: EndpointId,
    token: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let link = node.attach_relay(MediaRelayConfig::iroh(relay).with_token(token.parse()?))?;
    // Later, with a fresh token:
    link.tokens().set(vec![token.parse()?]);
    Ok(())
}
```

When the media relay refuses the token, the link reports
`MediaRelayStatus::Refused(Refusal::Unauthorized)`, or `Refusal::Expired` for
an expired one, and keeps redialing with backoff until you set a fresh token.

## On the media relay

`--auth-key` makes a media relay verify JWTs, which both browsers and iroh
nodes can present, and `--rcan-principal` makes it accept chains from that
key, which only iroh nodes can present. Either makes it private. The
[media relay's access reference](../reference/relay.md#access) says what each
token grants, and how pulls and token lifetimes work.

With `irl`, keys and chains come from the command line. `irl key <NAME>`
prints the public key of a stored key, and makes the key on first use. Keys
live in `<config dir>/iroh-live/secret_keys/`, readable by this user only.
The operator keeps the principal key, and each member and device has its
own:

```sh
# On the operator's machine: the principal. The media relay gets its public
# key, and lets anyone publish at their spots while only members watch.
irl key team
iroh-live-relay --rcan-principal <TEAM_KEY> --auth-own-paths everyone

# On alice's machine and on her camera: their keys.
irl key alice
irl key cam

# The operator issues membership to alice for 30 days.
irl rcan mint --key team --to <ALICE_KEY> --subscribe-all --ttl 30d --out alice.chain

# Alice delegates it to her camera for 8 hours.
irl rcan delegate alice.chain --key alice --to <CAM_KEY> --ttl 8h --out cam.chain

# The camera publishes with its key and the chain.
irl publish --key cam --relay <RELAY_ENDPOINT_ID> --relay-token-file cam.chain
```

A JWT works the same way: `--relay-token-file publisher.jwt`, or the
`IRL_RELAY_TOKEN` environment variable. Avoid `--relay-token <TOKEN>`, since
other users of the machine can read a command line.

## Where to go next

- The [`policy` API docs](https://iroh.live/api/iroh_live_node/policy/index.html) list the verifiers and their limits.
- [Control access](control-access.md) has the policies without tokens.
