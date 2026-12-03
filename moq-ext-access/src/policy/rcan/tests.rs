use std::{
    collections::BTreeSet,
    fmt,
    sync::{Arc, Mutex},
};

use ed25519_dalek::SigningKey;

use super::*;
use crate::{SessionRequest, policy::Event};

/// A peer id that is an ed25519 public key, as iroh's is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Device([u8; 32]);

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&data_encoding::HEXLOWER.encode(&self.0))
    }
}

impl Borrow<[u8; 32]> for Device {
    fn borrow(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Returns the signing key made from 32 bytes of `seed`.
fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

/// Returns the peer id of the holder of `key`.
fn device(key: &SigningKey) -> Device {
    Device(key.verifying_key().to_bytes())
}

/// Parses `prefix`, which must be valid.
fn prefix(prefix: &str) -> Prefix {
    prefix.parse().expect("a prefix")
}

/// Returns a capability to publish under `prefix`.
fn publish_under(prefix: &str) -> MoqCapability {
    MoqCapability::new().with_publish(self::prefix(prefix))
}

/// Returns the time `hours` from now.
fn hours(hours: u64) -> SystemTime {
    SystemTime::now() + Duration::from_secs(hours * 3600)
}

/// Returns a chain of one link from `principal` to `to`, under the default mount.
fn issue(principal: &SigningKey, to: &SigningKey, capability: &MoqCapability) -> Chain {
    Chain::issue(
        principal,
        to.verifying_key(),
        capability,
        DEFAULT_MOUNT,
        hours(2),
    )
}

/// Verifies `token` as presented by the holder of `peer` at its connect.
fn verify(verifier: &RcanVerifier, peer: &SigningKey, token: &str) -> Decision {
    let request = PeerRequest::new(device(peer), SessionRequest::default(), Event::Connect);
    verifier.verify(token, &request)
}

/// Returns a verifier of alice's chains.
fn alice_verifier() -> RcanVerifier {
    RcanVerifier::new(key(1).verifying_key())
}

/// Returns the binary form of `links`, as a chain holds them.
fn chain_bytes(links: &[Vec<u8>]) -> Vec<u8> {
    let mut out = postcard::to_stdvec(&(links.len() as u64)).expect("a varint");
    for link in links {
        out.extend(postcard::to_stdvec(&(link.len() as u64)).expect("a varint"));
        out.extend_from_slice(link);
    }
    out
}

/// Returns `link`'s encoding with its signature broken.
fn forged(link: &Delegation<ResourceCap>) -> Vec<u8> {
    let mut bytes = link.encode();
    *bytes.last_mut().expect("a signature") ^= 1;
    bytes
}

/// Returns a chain of `links` signed as they are, without the checks a chain's constructors make.
fn raw_chain(links: Vec<Delegation<ResourceCap>>) -> Chain {
    Chain::from_bytes(&chain_bytes(
        &links.iter().map(Delegation::encode).collect::<Vec<_>>(),
    ))
    .expect("a well-formed chain")
}

#[test]
fn a_one_link_chain_admits_its_holder() {
    let (alice, bob) = (key(1), key(2));
    let chain = issue(&alice, &bob, &publish_under("spaces/alice/bob"));
    let authorization = verify(&alice_verifier(), &bob, &chain.to_token()).expect("admitted");
    assert!(authorization.grant.allows_publish("spaces/alice/bob/cam"));
    assert!(!authorization.grant.allows_publish("spaces/alice/carol/cam"));
    assert!(!authorization.grant.allows_subscribe("spaces/alice/bob/cam"));
}

#[test]
fn a_two_link_chain_admits_the_device_with_the_narrower_grant() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let chain = issue(&alice, &bob, &publish_under("bob"))
        .delegate_narrowed(
            &bob,
            phone.verifying_key(),
            &publish_under("bob/phone"),
            DEFAULT_MOUNT,
            hours(1),
        )
        .expect("bob holds the chain");
    assert_eq!(chain.link_count(), 2);
    assert_eq!(chain.principal(), alice.verifying_key());
    assert_eq!(chain.holder(), phone.verifying_key());
    let grant = verify(&alice_verifier(), &phone, &chain.to_token())
        .expect("admitted")
        .grant;
    assert!(grant.allows_publish("bob/phone/cam"));
    assert!(!grant.allows_publish("bob/laptop/cam"));
}

/// A later link that names more than the links before it grants no more: the chain grants their meet.
#[test]
fn a_wider_later_link_is_narrowed_to_the_meet() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let issued = issue(&alice, &bob, &publish_under("bob"));
    let wider = Delegation::delegate(
        &bob,
        phone.verifying_key(),
        alice.verifying_key(),
        &MoqCapability::all().to_resource(DEFAULT_MOUNT),
        link_expiry(hours(1)),
    );
    let chain = raw_chain(vec![issued.links[0].clone(), wider]);
    let grant = verify(&alice_verifier(), &phone, &chain.to_token())
        .expect("admitted with the meet")
        .grant;
    assert!(grant.allows_publish("bob/cam"));
    assert!(!grant.allows_publish("carol/cam"));
    assert!(!grant.allows_subscribe("bob/cam"));
}

#[test]
fn a_chain_presented_by_another_peer_rejects() {
    let (alice, bob, mallory) = (key(1), key(2), key(9));
    let chain = issue(&alice, &bob, &publish_under("bob"));
    verify(&alice_verifier(), &mallory, &chain.to_token()).expect_err("rejected");
}

/// With a service, a chain whose last link the peer addressed to the service admits the peer.
#[test]
fn a_chain_addressed_to_the_service_admits_its_signer() {
    let (alice, bob, relay, mallory) = (key(1), key(2), key(7), key(9));
    let gate = issue(&alice, &bob, &publish_under("bob"))
        .delegate(&bob, relay.verifying_key(), hours(1))
        .expect("bob holds the chain");
    let token = gate.to_token();
    verify(&alice_verifier(), &bob, &token).expect_err("no service, no gate form");
    let at_relay = alice_verifier().with_service(relay.verifying_key());
    let grant = verify(&at_relay, &bob, &token).expect("admitted").grant;
    assert!(grant.allows_publish("bob/cam"));
    // Only the key that signed the last link may present it.
    verify(&at_relay, &mallory, &token).expect_err("another signer");
    // Another service does not accept it.
    let elsewhere = alice_verifier().with_service(key(8).verifying_key());
    verify(&elsewhere, &bob, &token).expect_err("addressed to another service");
}

#[test]
fn an_expired_link_rejects_as_expired() {
    let (alice, bob) = (key(1), key(2));
    let chain = Chain::issue(
        &alice,
        bob.verifying_key(),
        &publish_under("bob"),
        DEFAULT_MOUNT,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1),
    );
    let rejection = verify(&alice_verifier(), &bob, &chain.to_token()).expect_err("rejected");
    assert!(matches!(rejection.code(), moq_net::Error::Expired));
}

#[test]
fn an_expired_chain_from_someone_else_is_unauthorized_not_expired() {
    let (mallory, bob) = (key(9), key(2));
    let chain = Chain::issue(
        &mallory,
        bob.verifying_key(),
        &publish_under("bob"),
        DEFAULT_MOUNT,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1),
    );
    let rejection = verify(&alice_verifier(), &bob, &chain.to_token()).expect_err("rejected");
    assert!(
        matches!(rejection.code(), moq_net::Error::Unauthorized),
        "{:?}",
        rejection.code()
    );
}

/// The link count is read before any link, so a long chain costs no signature check.
#[test]
fn a_chain_over_the_link_limit_is_refused_before_any_signature() {
    let (alice, bob) = (key(1), key(2));
    let link = forged(&issue(&alice, &bob, &publish_under("bob")).links[0]);
    let links = vec![link; MAX_LINKS + 1];
    let err = Chain::from_bytes(&chain_bytes(&links)).expect_err("too many");
    assert!(
        matches!(err, ChainError::TooManyLinks { links } if links == MAX_LINKS + 1),
        "{err}"
    );
    // The count alone decides: no link follows it. The count is a one-byte varint.
    let count = u8::try_from(MAX_LINKS + 1).expect("a one-byte varint");
    let err = Chain::from_bytes(&[count]).expect_err("too many");
    assert!(matches!(err, ChainError::TooManyLinks { .. }), "{err}");
    // At the limit, the forged signature is what fails.
    let err = Chain::from_bytes(&chain_bytes(&links[..1])).expect_err("forged");
    assert!(matches!(err, ChainError::BadSignature), "{err}");
}

/// Links that do not follow each other are refused before any signature.
#[test]
fn a_broken_chain_is_refused_before_any_signature() {
    let (alice, bob, phone, mallory) = (key(1), key(2), key(3), key(9));
    let issued = forged(&issue(&alice, &bob, &publish_under("bob")).links[0]);
    // Signed by mallory, whom nobody delegated to.
    let skipped = Delegation::delegate(
        &mallory,
        phone.verifying_key(),
        alice.verifying_key(),
        &publish_under("bob").to_resource(DEFAULT_MOUNT),
        link_expiry(hours(1)),
    );
    let err =
        Chain::from_bytes(&chain_bytes(&[issued.clone(), forged(&skipped)])).expect_err("broken");
    assert!(matches!(err, ChainError::Broken), "{err}");
    // Linked, but delegating another principal's capability.
    let regrafted = Delegation::delegate(
        &bob,
        phone.verifying_key(),
        mallory.verifying_key(),
        &publish_under("bob").to_resource(DEFAULT_MOUNT),
        link_expiry(hours(1)),
    );
    let err = Chain::from_bytes(&chain_bytes(&[issued, forged(&regrafted)])).expect_err("broken");
    assert!(matches!(err, ChainError::Broken), "{err}");
}

/// The first issuer can be read without a signature check, so a foreign chain costs none.
#[test]
fn the_principal_is_read_before_any_signature() {
    let (mallory, bob) = (key(9), key(2));
    let link = forged(&issue(&mallory, &bob, &publish_under("bob")).links[0]);
    let token = format!(
        "{CHAIN_PREFIX}{}",
        data_encoding::BASE32_NOPAD
            .encode(&chain_bytes(&[link]))
            .to_ascii_lowercase()
    );
    assert_eq!(
        Chain::peek_principal(&token).expect("well-formed"),
        mallory.verifying_key()
    );
    let err = token.parse::<Chain>().expect_err("forged");
    assert!(matches!(err, ChainError::BadSignature), "{err}");
}

#[test]
fn a_link_over_the_size_limit_is_refused() {
    let err = Chain::from_bytes(&chain_bytes(&[vec![2; MAX_LINK_BYTES + 1]])).expect_err("large");
    assert!(matches!(err, ChainError::TooLarge), "{err}");
    let huge = format!("{CHAIN_PREFIX}{}", "a".repeat(64 * 1024));
    let err = huge.parse::<Chain>().expect_err("large");
    assert!(matches!(err, ChainError::TooLarge), "{err}");
}

#[test]
fn a_version_1_chain_is_refused() {
    let err = "rcan1:aaaa".parse::<Chain>().expect_err("version 1");
    assert!(matches!(err, ChainError::Version1), "{err}");
    assert!(Chain::is_chain("rcan1:aaaa"));
    let mut link = issue(&key(1), &key(2), &publish_under("bob")).links[0].encode();
    link[0] = 0x01;
    let err = Chain::from_bytes(&chain_bytes(&[link])).expect_err("version 1");
    assert!(matches!(err, ChainError::Version1), "{err}");
}

#[test]
fn a_malformed_token_rejects() {
    let bob = key(2);
    for token in ["", "rcan2:", "rcan2:!!", "jwt", "rcan2:aaaa"] {
        verify(&alice_verifier(), &bob, token).expect_err(token);
    }
    let empty = chain_bytes(&[]);
    assert!(matches!(
        Chain::from_bytes(&empty).expect_err("empty"),
        ChainError::Empty
    ));
    let trailing = {
        let mut bytes = issue(&key(1), &bob, &publish_under("bob")).to_bytes();
        bytes.push(0);
        bytes
    };
    assert!(matches!(
        Chain::from_bytes(&trailing).expect_err("trailing"),
        ChainError::Malformed { .. }
    ));
    // A link count that is not in its shortest form.
    assert!(matches!(
        Chain::from_bytes(&[0x81, 0x00]).expect_err("not canonical"),
        ChainError::Malformed { .. }
    ));
    let jwt = "a.signed.jwt".parse::<Chain>().expect_err("no chain");
    assert!(matches!(jwt, ChainError::NotAChain), "{jwt}");
}

#[test]
fn a_chain_round_trips_through_its_token_and_its_bytes() {
    let (alice, bob) = (key(1), key(2));
    let chain = Chain::issue(
        &alice,
        bob.verifying_key(),
        &publish_under("bob"),
        DEFAULT_MOUNT,
        SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000_000),
    );
    let parsed: Chain = chain.to_token().parse().expect("decodes");
    assert_eq!(parsed, chain);
    assert_eq!(parsed.to_string(), chain.to_token());
    assert!(Chain::is_chain(&parsed.to_token()));
    assert!(!Chain::is_chain("a.signed.jwt"));
    assert_eq!(
        Chain::from_bytes(&chain.to_bytes()).expect("decodes"),
        chain
    );
    let token = moq_net::auth::Token::from(&chain);
    assert_eq!(token.as_str(), chain.to_token());
    assert_eq!(
        parsed.expires(),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000_001))
    );
    // The base32 may be in either case.
    let token = chain.to_token();
    let upper = format!(
        "{CHAIN_PREFIX}{}",
        token[CHAIN_PREFIX.len()..].to_ascii_uppercase()
    );
    assert_eq!(upper.parse::<Chain>().expect("decodes"), chain);
}

/// The container is a postcard sequence of rcan's encoded links, which another tool reads as such.
#[test]
fn the_binary_form_is_a_sequence_of_encoded_links() {
    let chain = issue(&key(1), &key(2), &publish_under("bob"))
        .delegate(&key(2), key(3).verifying_key(), hours(1))
        .expect("delegated");
    let links: Vec<Delegation> = postcard::from_bytes(&chain.to_bytes()).expect("opaque links");
    assert_eq!(links.len(), 2);
    assert_eq!(links[1].encode(), chain.links[1].encode());
    assert_eq!(
        Chain::from_bytes(&postcard::to_stdvec(&links).expect("encodes")).expect("decodes"),
        chain
    );
}

#[test]
fn the_earliest_link_sets_the_expiry() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let chain = Chain::issue(
        &alice,
        bob.verifying_key(),
        &publish_under("bob"),
        DEFAULT_MOUNT,
        SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000),
    )
    .delegate(
        &bob,
        phone.verifying_key(),
        SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000_000),
    )
    .expect("delegated");
    let authorization = verify(&alice_verifier(), &phone, &chain.to_token()).expect("admitted");
    assert_eq!(
        authorization.expires,
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000_001))
    );
    assert!(chain.every_link_expires());
}

/// A link that never expires is reported, so a node can refuse it, and the others still bound the chain.
#[test]
fn a_link_that_never_expires_is_reported() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let cap = publish_under("bob").to_resource(DEFAULT_MOUNT);
    let forever = Delegation::issue(&alice, bob.verifying_key(), &cap, Expires::Never);
    let chain = raw_chain(vec![forever.clone()]);
    assert!(!chain.every_link_expires());
    assert_eq!(chain.expires(), None);
    let bounded = Delegation::delegate(
        &bob,
        phone.verifying_key(),
        alice.verifying_key(),
        &cap,
        Expires::At(3_000_000_000),
    );
    let chain = raw_chain(vec![forever, bounded]);
    assert!(!chain.every_link_expires());
    assert_eq!(
        chain.expires(),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000_001))
    );
}

#[test]
fn a_root_limits_the_grant() {
    let (alice, bob) = (key(1), key(2));
    let chain = issue(
        &alice,
        &bob,
        &MoqCapability::new()
            .with_publish(prefix("spaces/alice/bob"))
            .with_subscribe(Prefixes::all()),
    );
    let verifier = alice_verifier().with_root(prefix("spaces/alice"));
    let grant = verify(&verifier, &bob, &chain.to_token())
        .expect("admitted")
        .grant;
    assert!(grant.allows_publish("spaces/alice/bob/cam"));
    assert!(grant.allows_subscribe("spaces/alice/carol/cam"));
    assert!(!grant.allows_subscribe("spaces/alicea/cam"));
    assert!(!grant.allows_subscribe("live/cam"));
    // A chain entirely outside the root grants nothing there, which rejects.
    let outside = issue(&alice, &bob, &publish_under("spaces/alicea"));
    let rejection = verify(&verifier, &bob, &outside.to_token()).expect_err("outside");
    assert!(rejection.reason().contains("grants no path"), "{rejection}");
}

#[test]
fn a_chain_for_another_mount_grants_nothing() {
    let (alice, bob) = (key(1), key(2));
    let chain = Chain::issue(
        &alice,
        bob.verifying_key(),
        &publish_under("live"),
        "moq-eu",
        hours(1),
    );
    let token = chain.to_token();
    verify(&alice_verifier(), &bob, &token).expect_err("another mount");
    let grant = verify(&alice_verifier().with_mount("moq-eu"), &bob, &token)
        .expect("admitted")
        .grant;
    assert!(grant.allows_publish("live/cam"));
}

/// A grant without the trailing slash names one key, which is no moq path.
#[test]
fn a_grant_without_the_trailing_slash_grants_nothing() {
    let (alice, bob) = (key(1), key(2));
    // `read,write:moq/live/alice`: the single key, up to the key with a zero byte after it.
    let key_bytes = b"moq/live/alice";
    let mut bytes = vec![1, 0, 2, key_bytes.len() as u8];
    bytes.extend_from_slice(key_bytes);
    bytes.extend_from_slice(&[(Verb::Read | Verb::Write).bits(), key_bytes.len() as u8 + 1]);
    bytes.extend_from_slice(key_bytes);
    bytes.extend_from_slice(&[0, 0]);
    let cap = <ResourceCap as rcan::CapabilityEncoding>::decode(&bytes).expect("canonical");
    let chain = raw_chain(vec![Delegation::issue(
        &alice,
        bob.verifying_key(),
        &cap,
        link_expiry(hours(1)),
    )]);
    verify(&alice_verifier(), &bob, &chain.to_token()).expect_err("no moq path");
    let summary = &chain.describe(DEFAULT_MOUNT)[0];
    assert!(summary.grants.is_empty());
    assert_eq!(summary.foreign, ["read,write:moq/live/alice"]);
    // A byte prefix without the slash, which reaches `moq/live/alicea/` too, grants nothing either.
    let mut cap = ResourceCap::default();
    cap.grant_prefix(key_bytes, Verb::Read | Verb::Write);
    let chain = raw_chain(vec![Delegation::issue(
        &alice,
        bob.verifying_key(),
        &cap,
        link_expiry(hours(1)),
    )]);
    verify(&alice_verifier(), &bob, &chain.to_token()).expect_err("no moq path");
}

/// Grants on other resources ride along, and a moq node ignores them.
#[test]
fn grants_on_other_resources_are_ignored() {
    let (alice, bob) = (key(1), key(2));
    let mut cap = publish_under("live/bob").to_resource(DEFAULT_MOUNT);
    cap.grant_prefix(b"secret/app/", Verb::Read | Verb::List);
    let chain = raw_chain(vec![Delegation::issue(
        &alice,
        bob.verifying_key(),
        &cap,
        link_expiry(hours(1)),
    )]);
    let grant = verify(&alice_verifier(), &bob, &chain.to_token())
        .expect("admitted")
        .grant;
    assert_eq!(grant.publish, Prefixes::from(prefix("live/bob")));
    assert!(grant.subscribe.is_empty());
    let summary = &chain.describe(DEFAULT_MOUNT)[0];
    assert_eq!(summary.grants, ["write:moq/live/bob/"]);
    assert_eq!(summary.foreign, ["read,list:secret/app/"]);
}

/// A pull needs `read` and `use` on the ticket's path, in every link.
#[test]
fn a_pull_needs_read_and_use() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let reader = MoqCapability::new().with_subscribe(prefix("live"));
    let puller = reader.clone().with_pull(prefix("live/alice"));
    let token = issue(&alice, &bob, &puller).to_token();
    let pulls = alice_verifier()
        .verify_pull(&token.parse::<Chain>().expect("decodes"), &device(&bob))
        .expect("may pull")
        .grant;
    assert!(pulls.allows_subscribe("live/alice/cam"));
    assert!(!pulls.allows_subscribe("live/carol/cam"));
    assert!(pulls.publish.is_empty());
    // The session's own grant is unchanged by the pull verb.
    let grant = verify(&alice_verifier(), &bob, &token)
        .expect("admitted")
        .grant;
    assert!(grant.allows_subscribe("live/carol/cam"));

    // Reading alone allows no pull.
    let chain = issue(&alice, &bob, &reader);
    let rejection = alice_verifier()
        .verify_pull(&chain, &device(&bob))
        .expect_err("no use");
    assert!(rejection.reason().contains("no pulls"), "{rejection}");
    // Nor does `use` without `read`.
    let chain = issue(
        &alice,
        &bob,
        &MoqCapability::new()
            .with_subscribe(prefix("other"))
            .with_pull(prefix("live")),
    );
    alice_verifier()
        .verify_pull(&chain, &device(&bob))
        .expect_err("use without read");
    // A narrowed link without `use` drops the pull, though the first link has it.
    let narrowed = issue(&alice, &bob, &puller)
        .delegate_narrowed(
            &bob,
            phone.verifying_key(),
            &reader,
            DEFAULT_MOUNT,
            hours(1),
        )
        .expect("narrower");
    alice_verifier()
        .verify_pull(&narrowed, &device(&phone))
        .expect_err("the second link drops use");
}

/// A set of revoked links, for tests.
#[derive(Debug, Default)]
struct Revoked(Mutex<BTreeSet<Vec<u8>>>);

impl Revocations for Revoked {
    fn is_revoked(&self, link: &[u8]) -> bool {
        self.0.lock().expect("poisoned").contains(link)
    }
}

#[test]
fn a_revoked_link_rejects_the_chain() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let chain = issue(&alice, &bob, &publish_under("bob"))
        .delegate(&bob, phone.verifying_key(), hours(1))
        .expect("delegated");
    let revoked = Arc::new(Revoked::default());
    let verifier = alice_verifier().with_revocations(revoked.clone());
    verify(&verifier, &phone, &chain.to_token()).expect("nothing revoked");
    let line = chain.link_string(1).expect("a second link");
    let bytes = data_encoding::BASE32_NOPAD_NOCASE
        .decode(line.as_bytes())
        .expect("base32");
    revoked.0.lock().expect("poisoned").insert(bytes);
    let rejection = verify(&verifier, &phone, &chain.to_token()).expect_err("revoked");
    assert!(rejection.reason().contains("link 2"), "{rejection}");
    assert!(matches!(rejection.code(), moq_net::Error::Unauthorized));
    assert_eq!(chain.link_string(2), None);
}

#[test]
fn an_auto_delegation_forwards_the_grant() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let issued = issue(&alice, &bob, &publish_under("bob"));
    let auto = Delegation::auto_delegate(
        &bob,
        phone.verifying_key(),
        &publish_under("bob").to_resource(DEFAULT_MOUNT),
        link_expiry(hours(1)),
    );
    let chain = raw_chain(vec![issued.links[0].clone(), auto]);
    assert!(chain.describe(DEFAULT_MOUNT)[1].auto);
    let grant = verify(&alice_verifier(), &phone, &chain.to_token())
        .expect("admitted")
        .grant;
    assert!(grant.allows_publish("bob/cam"));
}

#[test]
fn a_chain_refuses_a_wider_delegation_and_a_foreign_signer() {
    let (alice, bob, phone, mallory) = (key(1), key(2), key(3), key(9));
    let issued = issue(&alice, &bob, &publish_under("bob"));
    let wider = issued
        .delegate_narrowed(
            &bob,
            phone.verifying_key(),
            &publish_under("carol"),
            DEFAULT_MOUNT,
            hours(1),
        )
        .expect_err("wider");
    assert!(matches!(wider, ChainError::Wider), "{wider}");
    let foreign = issued
        .delegate(&mallory, phone.verifying_key(), hours(1))
        .expect_err("not the holder");
    assert!(matches!(foreign, ChainError::NotHolder), "{foreign}");
}

#[test]
fn a_chain_refuses_a_link_past_the_limit() {
    let keys: Vec<SigningKey> = (1..=10).map(key).collect();
    let mut chain = issue(&keys[0], &keys[1], &publish_under("bob"));
    for pair in keys[1..].windows(2).take(MAX_LINKS - 1) {
        chain = chain
            .delegate(&pair[0], pair[1].verifying_key(), hours(1))
            .expect("below the limit");
    }
    assert_eq!(chain.link_count(), MAX_LINKS);
    verify(&alice_verifier(), &keys[MAX_LINKS], &chain.to_token()).expect("at the limit");
    let err = chain
        .delegate(&keys[MAX_LINKS], keys[0].verifying_key(), hours(1))
        .expect_err("past the limit");
    assert!(
        matches!(err, ChainError::TooManyLinks { links } if links == MAX_LINKS + 1),
        "{err}"
    );
}

#[test]
fn a_chain_from_another_principal_rejects() {
    let (eve, bob) = (key(8), key(2));
    let chain = issue(&eve, &bob, &publish_under("bob"));
    let rejection = verify(&alice_verifier(), &bob, &chain.to_token()).expect_err("rejected");
    assert!(
        rejection.reason().contains("another principal"),
        "{rejection}"
    );
}

#[test]
fn a_peer_id_that_is_no_ed25519_key_rejects() {
    let chain = issue(&key(1), &key(2), &publish_under("bob"));
    // Some 32-byte strings are no point on the curve.
    let bytes = (0..=u8::MAX)
        .map(|byte| [byte; 32])
        .find(|bytes| VerifyingKey::from_bytes(bytes).is_err())
        .expect("a byte string that is no key");
    let request = PeerRequest::new(Device(bytes), SessionRequest::default(), Event::Connect);
    let rejection = alice_verifier()
        .verify(&chain.to_token(), &request)
        .expect_err("rejected");
    assert!(rejection.reason().contains("ed25519"), "{rejection}");
}

#[test]
fn a_capability_maps_to_its_resources_and_back() {
    let capability = MoqCapability::new()
        .with_subscribe(prefix("live"))
        .with_publish(prefix("live/alice"))
        .with_pull(prefix("live/alice"));
    let cap = capability.to_resource(DEFAULT_MOUNT);
    assert_eq!(
        MoqCapability::from_resource(&cap, DEFAULT_MOUNT),
        capability
    );
    assert_eq!(
        cap.spell(DEFAULT_MOUNT)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>(),
        ["read:moq/live/", "write,use:moq/live/alice/"]
    );
    let all = MoqCapability::all().to_resource(DEFAULT_MOUNT);
    assert_eq!(all, ResourceCap::prefix(b"moq/", Verb::Read | Verb::Write));
}
