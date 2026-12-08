use std::{
    collections::BTreeSet,
    fmt,
    sync::{Arc, Mutex},
};

use ed25519_dalek::SigningKey;
use rcan::CapabilityEncoding;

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
    Chain::issue(principal, to.verifying_key(), capability, hours(2))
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
    postcard::to_stdvec(links).expect("encoding into a vec cannot fail")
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
        .delegate(
            &bob,
            phone.verifying_key(),
            Some(&publish_under("bob/phone")),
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
        &ResourceCap(MoqCapability::all()),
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

#[test]
fn an_expired_link_rejects_as_expired() {
    let (alice, bob) = (key(1), key(2));
    let chain = Chain::issue(
        &alice,
        bob.verifying_key(),
        &publish_under("bob"),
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
        SystemTime::UNIX_EPOCH + Duration::from_secs(1),
    );
    let rejection = verify(&alice_verifier(), &bob, &chain.to_token()).expect_err("rejected");
    assert!(
        matches!(rejection.code(), moq_net::Error::Unauthorized),
        "{:?}",
        rejection.code()
    );
}

#[test]
fn a_chain_over_the_link_limit_is_refused() {
    let (alice, bob) = (key(1), key(2));
    let link = issue(&alice, &bob, &publish_under("bob")).links[0].encode();
    let links = vec![link; MAX_LINKS + 1];
    let err = Chain::from_bytes(&chain_bytes(&links)).expect_err("too many");
    assert!(
        matches!(err, ChainError::TooManyLinks { links } if links == MAX_LINKS + 1),
        "{err}"
    );
}

/// Links must follow each other from one principal, and carry a valid signature.
#[test]
fn a_broken_or_forged_chain_is_refused() {
    let (alice, bob, phone, mallory) = (key(1), key(2), key(3), key(9));
    let issued = issue(&alice, &bob, &publish_under("bob")).links[0].encode();
    // Signed by mallory, whom nobody delegated to.
    let skipped = Delegation::delegate(
        &mallory,
        phone.verifying_key(),
        alice.verifying_key(),
        &ResourceCap(publish_under("bob")),
        link_expiry(hours(1)),
    );
    // Linked, but delegating another principal's capability.
    let regrafted = Delegation::delegate(
        &bob,
        phone.verifying_key(),
        mallory.verifying_key(),
        &ResourceCap(publish_under("bob")),
        link_expiry(hours(1)),
    );
    for link in [skipped, regrafted] {
        let err =
            Chain::from_bytes(&chain_bytes(&[issued.clone(), link.encode()])).expect_err("broken");
        assert!(matches!(err, ChainError::Broken), "{err}");
    }
    let forged = forged(&issue(&alice, &bob, &publish_under("bob")).links[0]);
    let err = Chain::from_bytes(&chain_bytes(&[forged])).expect_err("forged");
    assert!(matches!(err, ChainError::BadSignature), "{err}");
}

/// A principal's first link followed by links that do not follow it is refused as broken, before their signatures are checked.
///
/// Anyone who holds a principal's first link, as a ticket carries it, can
/// add links signed with keys of their own. Each such signature verifies,
/// so only checking the links' issuers first keeps the relay from
/// verifying all of them.
#[test]
fn links_that_do_not_follow_are_refused_before_their_signatures() {
    let (alice, bob, mallory) = (key(1), key(2), key(9));
    let issued = issue(&alice, &bob, &publish_under("bob")).links[0].encode();
    // Signed by mallory, whom nobody delegated to, with the signature broken:
    // checked first, it would be refused as a bad signature.
    let junk = Delegation::delegate(
        &mallory,
        mallory.verifying_key(),
        alice.verifying_key(),
        &ResourceCap(publish_under("bob")),
        link_expiry(hours(1)),
    );
    let chain = chain_bytes(&[issued, forged(&junk), forged(&junk)]);
    let err = Chain::from_bytes(&chain).expect_err("broken");
    assert!(matches!(err, ChainError::Broken), "{err}");
    // A verifier refuses it as unauthorized, like any chain that does not decode.
    let token = format!(
        "{CHAIN_PREFIX}{}",
        data_encoding::BASE32_NOPAD
            .encode(&chain)
            .to_ascii_lowercase()
    );
    let rejection = verify(&alice_verifier(), &bob, &token).expect_err("broken");
    assert!(
        matches!(rejection.code(), moq_net::Error::Unauthorized),
        "{rejection}"
    );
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
        .delegate(&key(2), key(3).verifying_key(), None, hours(1))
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
        SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000),
    )
    .delegate(
        &bob,
        phone.verifying_key(),
        None,
        SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000_000),
    )
    .expect("delegated");
    let authorization = verify(&alice_verifier(), &phone, &chain.to_token()).expect("admitted");
    assert_eq!(
        authorization.expires,
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000_001))
    );
    assert_eq!(
        chain.latest_expiry(),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_001))
    );
}

/// A link that never expires is reported, so a node can refuse it, and the others still bound the chain.
#[test]
fn a_link_that_never_expires_is_reported() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let cap = ResourceCap(publish_under("bob"));
    let forever = Delegation::issue(&alice, bob.verifying_key(), &cap, Expires::Never);
    let chain = raw_chain(vec![forever.clone()]);
    assert_eq!(chain.latest_expiry(), None);
    assert_eq!(chain.expires(), None);
    let bounded = Delegation::delegate(
        &bob,
        phone.verifying_key(),
        alice.verifying_key(),
        &cap,
        Expires::At(3_000_000_000),
    );
    let chain = raw_chain(vec![forever, bounded]);
    assert_eq!(chain.latest_expiry(), None);
    assert_eq!(
        chain.expires(),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000_001))
    );
}

/// A link whose expiry the system clock cannot hold counts as one that never expires.
#[test]
fn an_expiry_past_the_clock_counts_as_never() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let cap = ResourceCap(publish_under("bob"));
    let far = Delegation::issue(&alice, bob.verifying_key(), &cap, Expires::At(u64::MAX));
    let bounded = Delegation::delegate(
        &bob,
        phone.verifying_key(),
        alice.verifying_key(),
        &cap,
        Expires::At(3_000_000_000),
    );
    let chain = raw_chain(vec![far, bounded]);
    assert_eq!(chain.latest_expiry(), None);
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

/// Grants on other resources ride along, and a moq node ignores them.
#[test]
fn grants_on_other_resources_are_ignored() {
    let (alice, bob) = (key(1), key(2));
    // `write:moq/live/bob/` and `read,list:secret/app/`.
    let bytes = resource::wire(
        resource::VERSION,
        0,
        &[
            (b"moq/live/bob/", 4),
            (b"moq/live/bob0", 0),
            (b"secret/app/", 1 | 2),
            (b"secret/app0", 0),
        ],
    );
    let cap = rcan::OpaqueCapability::decode(&bytes).expect("opaque bytes");
    let link = Delegation::issue(&alice, bob.verifying_key(), &cap, link_expiry(hours(1)));
    let chain = Chain::from_bytes(&chain_bytes(&[link.encode()])).expect("a chain");
    assert_eq!(
        chain.to_bytes(),
        chain_bytes(&[link.encode()]),
        "the bytes ride along"
    );
    let grant = verify(&alice_verifier(), &bob, &chain.to_token())
        .expect("admitted")
        .grant;
    assert_eq!(grant.publish, Prefixes::from(prefix("live/bob")));
    assert!(grant.subscribe.is_empty());
    let summary = &chain.describe()[0];
    assert_eq!(
        summary.capability.publish,
        Prefixes::from(prefix("live/bob"))
    );
    assert!(summary.ignored, "the link grants a resource outside moq/");
    let plain = issue(&alice, &bob, &publish_under("live/bob"));
    assert!(!plain.describe()[0].ignored);
}

/// A pull needs `read` and `use` on the ticket's path, in every link.
#[test]
fn a_pull_needs_read_and_use() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let reader = MoqCapability::new().with_subscribe(prefix("live"));
    let puller = reader.clone().with_pull(prefix("live/alice"));
    let token = issue(&alice, &bob, &puller).to_token();
    let pulls = alice_verifier()
        .verify_chain(
            &token.parse::<Chain>().expect("decodes"),
            &device(&bob),
            Purpose::Pull,
        )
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
        .verify_chain(&chain, &device(&bob), Purpose::Pull)
        .expect_err("no use");
    assert!(rejection.reason().contains("no pulls"), "{rejection}");
    // A narrowed link without `use` drops the pull, though the first link has it.
    let narrowed = issue(&alice, &bob, &puller)
        .delegate(&bob, phone.verifying_key(), Some(&reader), hours(1))
        .expect("narrower");
    alice_verifier()
        .verify_chain(&narrowed, &device(&phone), Purpose::Pull)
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
        .delegate(&bob, phone.verifying_key(), None, hours(1))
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

/// A revocation line decodes only as a whole, signed link, so a typo never leaves the link valid.
#[test]
fn a_revocation_line_is_a_signed_link() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let chain = issue(&alice, &bob, &publish_under("bob"))
        .delegate(&bob, phone.verifying_key(), None, hours(1))
        .expect("delegated");
    let line = chain.link_string(1).expect("a second link");
    let link = Chain::parse_link(&line).expect("a link");
    assert_eq!(link, chain.links[1].encode());
    assert_eq!(
        Chain::parse_link(&line.to_ascii_uppercase()).expect("any case"),
        link
    );
    // A signature that does not verify, as from a flipped character.
    let mut bytes = link.clone();
    *bytes.last_mut().expect("a signature") ^= 1;
    let flipped = data_encoding::BASE32_NOPAD
        .encode(&bytes)
        .to_ascii_lowercase();
    let err = Chain::parse_link(&flipped).expect_err("a bad signature");
    assert!(matches!(err, ChainError::BadSignature), "{err}");
    for bad in [
        chain.to_token(),
        format!("{line} # bob's phone"),
        format!("\u{feff}{line}"),
        line[..line.len() - 4].to_owned(),
        "mfrgg".to_owned(),
        String::new(),
    ] {
        Chain::parse_link(&bad).expect_err("not a link");
    }
}

/// An auto-delegation names no principal, so a chain that holds one is refused rather than forwarded.
#[test]
fn an_auto_delegation_is_refused() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let issued = issue(&alice, &bob, &publish_under("bob"));
    let auto = Delegation::auto_delegate(
        &bob,
        phone.verifying_key(),
        &ResourceCap(publish_under("bob")),
        link_expiry(hours(1)),
    );
    let bytes = chain_bytes(&[issued.links[0].encode(), auto.encode()]);
    let err = Chain::from_bytes(&bytes).expect_err("an auto link");
    assert!(matches!(err, ChainError::AutoDelegation), "{err}");
}

#[test]
fn a_chain_refuses_a_wider_delegation_and_a_foreign_signer() {
    let (alice, bob, phone, mallory) = (key(1), key(2), key(3), key(9));
    let issued = issue(&alice, &bob, &publish_under("bob"));
    let wider = issued
        .delegate(
            &bob,
            phone.verifying_key(),
            Some(&publish_under("carol")),
            hours(1),
        )
        .expect_err("wider");
    assert!(matches!(wider, ChainError::Wider), "{wider}");
    let foreign = issued
        .delegate(&mallory, phone.verifying_key(), None, hours(1))
        .expect_err("not the holder");
    assert!(matches!(foreign, ChainError::NotHolder), "{foreign}");
}

#[test]
fn a_chain_refuses_a_link_past_the_limit() {
    let keys: Vec<SigningKey> = (1..=10).map(key).collect();
    let mut chain = issue(&keys[0], &keys[1], &publish_under("bob"));
    for pair in keys[1..].windows(2).take(MAX_LINKS - 1) {
        chain = chain
            .delegate(&pair[0], pair[1].verifying_key(), None, hours(1))
            .expect("below the limit");
    }
    assert_eq!(chain.link_count(), MAX_LINKS);
    verify(&alice_verifier(), &keys[MAX_LINKS], &chain.to_token()).expect("at the limit");
    let err = chain
        .delegate(&keys[MAX_LINKS], keys[0].verifying_key(), None, hours(1))
        .expect_err("past the limit");
    assert!(
        matches!(err, ChainError::TooManyLinks { links } if links == MAX_LINKS + 1),
        "{err}"
    );
}

/// The link count and sizes are checked before any link decodes, so no signature is verified past them.
#[test]
fn the_limits_hold_before_any_signature() {
    // Links whose signatures are broken: decoding one would fail as a bad signature.
    let (alice, bob) = (key(1), key(2));
    let link = forged(&issue(&alice, &bob, &publish_under("bob")).links[0]);
    let err = Chain::from_bytes(&chain_bytes(&vec![link.clone(); MAX_LINKS + 1]))
        .expect_err("too many links");
    assert!(matches!(err, ChainError::TooManyLinks { .. }), "{err}");
    let mut long = link.clone();
    long.resize(MAX_LINK_BYTES + 1, 0);
    let err = Chain::from_bytes(&chain_bytes(&[link.clone(), long])).expect_err("a long link");
    assert!(matches!(err, ChainError::TooLarge), "{err}");
    let err = Chain::from_bytes(&chain_bytes(&[link])).expect_err("a bad signature");
    assert!(matches!(err, ChainError::BadSignature), "{err}");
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

/// A chain grants what its links carry, so one in memory equals the one its token decodes to.
///
/// A pull prefix outside the subscribe prefixes grants no pull, and a link
/// does not carry it.
#[test]
fn a_new_chain_grants_what_its_token_does() {
    let (alice, bob, phone) = (key(1), key(2), key(3));
    let stray = MoqCapability::new()
        .with_subscribe(prefix("live"))
        .with_pull(prefix("other"));
    let chain = issue(&alice, &bob, &stray);
    let parsed: Chain = chain.to_token().parse().expect("decodes");
    assert_eq!(chain, parsed);
    assert!(chain.capability().pull.is_empty());
    alice_verifier()
        .verify_chain(&chain, &device(&bob), Purpose::Session)
        .expect("the chain admits as its token does");
    let delegated = issue(&alice, &bob, &MoqCapability::all())
        .delegate(&bob, phone.verifying_key(), Some(&stray), hours(1))
        .expect("narrower");
    assert_eq!(
        delegated,
        delegated.to_token().parse::<Chain>().expect("decodes")
    );
}
