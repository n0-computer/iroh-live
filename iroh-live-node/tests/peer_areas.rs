//! Peer areas: grants above them, reads that name a publisher, media relay trust and claims.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use common::{Peer, dial_refused, has_session_with, live, publish, routed, step};
use iroh::SecretKey;
use iroh_live_node::{
    Audience, BroadcastTicket, Error, Grant, LinkKind, MediaRelayConfig, MediaRelayLink, Node,
    NodeConfig, PeerArea, PeerAreas, Via,
    policy::{self, PeerRequest},
    test_util::claim,
};
use moq_net::{Path, Prefix, Prefixes};
use n0_tracing_test::traced_test;

/// Parses `text` as a prefix.
fn prefix(text: &str) -> Prefix {
    text.parse().expect("a prefix")
}

/// Returns `live/{peer}` and `studio/a/{peer}`.
fn studio_areas() -> PeerAreas {
    PeerAreas::default()
        .with_area(PeerArea::new(prefix("studio/a")))
        .expect("apart from live")
}

/// Returns a node config that declares [`studio_areas`] and lets every peer publish under `publish`.
fn studio(publish: Prefixes) -> NodeConfig {
    NodeConfig::default()
        .with_peer_areas(studio_areas())
        .expect("declares live")
        .with_policy(policy::Open(Grant::publish_under(publish)))
}

/// Returns the grants that publish above a peer area of [`studio_areas`].
fn above_studio() -> [Prefixes; 2] {
    [Prefixes::all(), Prefixes::from(prefix("studio"))]
}

/// Attaches `node` to `relay`, a node that stands in for a media relay, trusted for `trusted`.
fn attach(node: &Node, relay: &Peer, trusted: &[&str]) -> MediaRelayLink {
    let config = trusted
        .iter()
        .fold(MediaRelayConfig::iroh(relay.id()), |config, trusted| {
            config.with_trusted_prefix(prefix(trusted))
        });
    node.attach_relay(config).expect("attach")
}

/// A grant above a peer area is refused, never cut, when a peer dials the node.
#[tokio::test]
#[traced_test]
async fn a_grant_above_a_peer_area_is_refused_at_admission() {
    for above in above_studio() {
        let alice = Peer::bare(studio(above.clone())).await;
        let bob = Peer::bare(NodeConfig::default()).await;
        dial_refused(step("bob dials alice", bob.node.connect(alice.id())).await).await;
        assert!(!has_session_with(&alice.node, bob.id()), "{above:?}");
        alice.shutdown().await;
        bob.shutdown().await;
    }
}

/// A grant above a peer area fails the node's own dial before any session runs.
#[tokio::test]
#[traced_test]
async fn a_grant_above_a_peer_area_fails_a_dial() {
    for above in above_studio() {
        let alice = Peer::bare(studio(above.clone())).await;
        let bob = Peer::bare(NodeConfig::default()).await;
        let err = step("alice dials bob", alice.node.connect(bob.id()))
            .await
            .expect_err("a grant above a peer area");
        assert!(matches!(err, Error::Rejected { .. }), "{above:?}: {err:#}");
        assert!(!has_session_with(&alice.node, bob.id()), "{above:?}");
        alice.shutdown().await;
        bob.shutdown().await;
    }
}

/// A policy that turns a grant above a peer area on reauthorize closes the live session.
#[tokio::test]
#[traced_test]
async fn a_reauthorize_to_a_grant_above_a_peer_area_closes_the_session() {
    for above in above_studio() {
        let current = Arc::new(Mutex::new(live()));
        let policy = {
            let current = current.clone();
            policy::from_fn(move |_request: &PeerRequest| {
                Ok(current.lock().expect("poisoned").clone())
            })
        };
        let config = NodeConfig::default()
            .with_peer_areas(studio_areas())
            .expect("declares live")
            .with_policy(policy);
        let alice = Peer::bare(config).await;
        let bob = Peer::bare(NodeConfig::default()).await;
        step("bob dials alice", bob.node.connect(alice.id()))
            .await
            .expect("a session");
        let session = step(
            "alice registers bob",
            common::session_with(&alice.node, bob.id()),
        )
        .await;

        *current.lock().expect("poisoned") = Grant::publish_under(above.clone());
        alice.node.reauthorize(bob.id());
        step("the session closes", session.closed()).await;
        alice.shutdown().await;
        bob.shutdown().await;
    }
}

/// A grant inside a peer area keeps exactly the holder's spot, and one beside it stays whole.
#[tokio::test]
#[traced_test]
async fn a_grant_at_a_peer_area_keeps_the_spot_and_one_beside_it_stays_whole() {
    let publish: Prefixes = [prefix("studio/a"), prefix("studio/main")]
        .into_iter()
        .collect();
    let alice = Peer::bare(studio(publish)).await;
    let bob = Peer::bare(NodeConfig::default()).await;
    step("bob dials alice", bob.node.connect(alice.id()))
        .await
        .expect("a session");
    let session = step(
        "alice registers bob",
        common::session_with(&alice.node, bob.id()),
    )
    .await;
    let grant = session.grant();
    let other = SecretKey::generate().public();
    assert!(grant.allows_publish(&format!("studio/a/{}/cam", bob.id())));
    assert!(!grant.allows_publish(&format!("studio/a/{other}/cam")));
    assert!(grant.allows_publish("studio/main/hd"));
    assert!(!grant.allows_publish("studio/b"));
    alice.shutdown().await;
    bob.shutdown().await;
}

/// A ticket read outside peer areas takes the publisher's sessions and trusted media relays only.
///
/// Alice never runs a node. Carol, whom bob's policy grants `studio`,
/// announces `studio/main` directly, and an untrusted media relay announces
/// it too, yet neither serves a read of alice's ticket, with either `Via`.
/// Reads that start while only those routes exist wait for the media relay
/// trusted for `studio`, and resolve over its link once it serves the path.
#[tokio::test]
#[traced_test]
async fn a_ticket_read_never_takes_an_untrusted_route() {
    let alice = SecretKey::generate().public();
    let ticket = BroadcastTicket::at(alice, Path::new("studio/main").expect("a path"));
    let studio = Grant::publish_under(prefix("studio"));
    let bob = Peer::bare(NodeConfig::default().with_policy(policy::Open(studio))).await;
    let (carol, untrusted, trusted) = (
        Peer::spawn().await,
        Peer::spawn().await,
        Peer::spawn().await,
    );
    let _carols = publish(&carol.node, "studio/main", Audience::Granted).expect("publish");
    let _forged = publish(&untrusted.node, "studio/main", Audience::Granted).expect("publish");
    step("carol dials bob", carol.node.connect(bob.id()))
        .await
        .expect("a session");
    let _untrusted = attach(&bob.node, &untrusted, &[]);
    routed(&bob.node, "studio/main").await;

    // Without a media relay trusted for studio, a relay read has no route.
    let err = step(
        "bob reads alice's ticket from relays",
        bob.node.subscribe_ticket(&ticket).via(Via::Relays),
    )
    .await
    .expect_err("no trusted media relay");
    assert!(matches!(err, Error::NoRoute { .. }), "{err:#}");

    // A read that took carol's or the untrusted relay's route would resolve
    // over that link before the trusted relay serves anything.
    let link = attach(&bob.node, &trusted, &["studio"]);
    let waiting: Vec<_> = [Via::Any, Via::Relays]
        .into_iter()
        .map(|via| {
            let read = bob.node.subscribe_ticket(&ticket).via(via).into_future();
            (via, tokio::spawn(read))
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    for (via, read) in &waiting {
        assert!(
            !read.is_finished(),
            "{via:?}: resolved before a trusted route"
        );
    }
    let _copy = publish(&trusted.node, "studio/main", Audience::Granted).expect("publish");
    for (via, read) in waiting {
        let read = step("bob reads alice's ticket through the trusted relay", read)
            .await
            .expect("the read task")
            .expect("subscribe");
        let serving = read.serving_link().expect("a serving link");
        assert_eq!(serving.id, link.id(), "{via:?}");
        assert_eq!(serving.kind, LinkKind::Relay, "{via:?}");
    }
    for node in [bob, carol, untrusted, trusted] {
        node.shutdown().await;
    }
}

/// A read that names a publisher never takes a media relay for another peer's spot root, nor for a path in no spot.
///
/// A media relay that keeps mallory to her spot still lets her publish at
/// exactly `live/<mallory>`, the root of the spot, and so does a relay in a
/// group's peer area where no peer group lives on bob. A ticket that names
/// alice for either path fails with a publisher mismatch, with either `Via`,
/// while a ticket that names mallory reads her broadcast through the relay.
/// A path inside a peer area that lies in no spot, such as `live/x/cam`,
/// takes no media relay for a read that names a publisher.
#[tokio::test]
#[traced_test]
async fn a_read_never_takes_a_relay_for_another_peers_spot_root() {
    let (alice, mallory) = (
        SecretKey::generate().public(),
        SecretKey::generate().public(),
    );
    let (live_root, room_root, spotless) = (
        format!("live/{mallory}"),
        format!("rooms/abc/{mallory}"),
        "live/x/cam".to_owned(),
    );
    let relay = Peer::spawn().await;
    let _forged: Vec<_> = [&live_root, &room_root, &spotless]
        .into_iter()
        .map(|path| publish(&relay.node, path, Audience::Granted).expect("publish"))
        .collect();
    let areas = PeerAreas::default()
        .with_area(PeerArea::per_group(prefix("rooms")))
        .expect("apart from live");
    let config = NodeConfig::default()
        .with_peer_areas(areas)
        .expect("declares live");
    let bob = Peer::bare(config).await;
    let link = attach(&bob.node, &relay, &["rooms"]);
    for path in [&live_root, &room_root, &spotless] {
        routed(&bob.node, path).await;
    }

    for path in [&live_root, &room_root] {
        let ticket = BroadcastTicket::at(alice, Path::new(path).expect("a path"));
        for via in [Via::Any, Via::Relays] {
            let err = step(
                "bob reads mallory's spot root as alice's",
                bob.node.subscribe_ticket(&ticket).via(via),
            )
            .await
            .expect_err("another peer's spot root");
            assert!(
                matches!(err, Error::PublisherMismatch { .. }),
                "{path} {via:?}: {err:#}"
            );
        }
        let ticket = BroadcastTicket::at(mallory, Path::new(path).expect("a path"));
        let read = step(
            "bob reads mallory's spot root through the relay",
            bob.node.subscribe_ticket(&ticket).via(Via::Relays),
        )
        .await
        .expect("subscribe");
        assert_eq!(
            read.serving_link().map(|serving| serving.id),
            Some(link.id()),
            "{path}"
        );
    }

    let err = step(
        "bob reads a path in no spot from relays",
        bob.node
            .subscribe(spotless.as_str())
            .from(alice)
            .via(Via::Relays),
    )
    .await
    .expect_err("no relay vouches for a path in no spot");
    assert!(matches!(err, Error::NoRoute { .. }), "{err:#}");
    for node in [bob, relay] {
        node.shutdown().await;
    }
}

/// A ticket read takes no media relay in a reserved prefix or at the prefix of a peer area per group, even one trusted there.
///
/// No peer publishes into bob at `admin/keys`, which bob reserves, nor at
/// exactly `rooms` beside `rooms/{group}/{peer}`, so a broadcast a media
/// relay serves there is never alice's. A ticket that names alice for
/// either path fails over media relays with no route, and over alice's
/// session as not granted, while a read without a publisher reads the same
/// paths through the relay.
#[tokio::test]
#[traced_test]
async fn a_ticket_read_takes_no_relay_where_no_peer_publishes() {
    let paths = ["admin/keys", "rooms"];
    let relay = Peer::spawn().await;
    let _forged: Vec<_> = paths
        .into_iter()
        .map(|path| publish(&relay.node, path, Audience::Granted).expect("publish"))
        .collect();
    let areas = PeerAreas::default()
        .with_area(PeerArea::per_group(prefix("rooms")))
        .and_then(|areas| areas.with_reserved(prefix("admin")))
        .expect("apart from live");
    let bob = Peer::bare(
        NodeConfig::default()
            .with_peer_areas(areas)
            .expect("declares live"),
    )
    .await;
    let alice = Peer::spawn().await;
    let link = attach(&bob.node, &relay, &["admin", "rooms"]);

    for path in paths {
        let read = step(
            "bob reads the path without a publisher",
            bob.node.subscribe(path).via(Via::Relays),
        )
        .await
        .expect("subscribe");
        assert_eq!(
            read.serving_link().map(|serving| serving.id),
            Some(link.id()),
            "{path}"
        );
        let ticket = BroadcastTicket::at(alice.id(), Path::new(path).expect("a path"));
        let err = step(
            "bob reads alice's ticket from relays",
            bob.node.subscribe_ticket(&ticket).via(Via::Relays),
        )
        .await
        .expect_err("no media relay vouches for alice here");
        assert!(matches!(err, Error::NoRoute { .. }), "{path}: {err:#}");
        let err = step(
            "bob reads alice's ticket",
            bob.node.subscribe_ticket(&ticket),
        )
        .await
        .expect_err("alice may not publish here");
        assert!(matches!(err, Error::NotGranted { .. }), "{path}: {err:#}");
    }
    for node in [bob, alice, relay] {
        node.shutdown().await;
    }
}

/// An untrusted media relay's announcements in an ungrouped peer area or a reserved prefix never enter the table.
#[tokio::test]
#[traced_test]
async fn an_untrusted_relay_never_brings_a_spot_or_a_reserved_path() {
    let alice = SecretKey::generate().public();
    let (fleet, live_cam, reserved) = (
        format!("fleet/{alice}/cam"),
        format!("live/{alice}/cam"),
        "admin/keys".to_owned(),
    );
    let areas = PeerAreas::default()
        .with_area(PeerArea::new(prefix("fleet")))
        .and_then(|areas| areas.with_reserved(prefix("admin")))
        .expect("apart from live");
    let config = || {
        NodeConfig::default()
            .with_peer_areas(areas.clone())
            .expect("declares live")
    };
    let relay = Peer::spawn().await;
    let _published: Vec<_> = [&fleet, &live_cam, &reserved]
        .into_iter()
        .map(|path| publish(&relay.node, path, Audience::Granted).expect("publish"))
        .collect();

    let bob = Peer::bare(config()).await;
    let _link = attach(&bob.node, &relay, &[]);
    // A link is trusted for live by default.
    routed(&bob.node, &live_cam).await;
    let table = bob.node.route_table();
    for path in [&fleet, &reserved] {
        let request =
            tokio::time::timeout(Duration::from_millis(500), table.request(path, None)).await;
        assert!(
            !matches!(request, Ok(Ok(_))),
            "{path}: an untrusted media relay's announcement entered the table"
        );
    }
    let read =
        tokio::time::timeout(Duration::from_secs(2), bob.node.subscribe(fleet.as_str())).await;
    assert!(
        !matches!(read, Ok(Ok(_))),
        "an untrusted media relay served alice's spot"
    );

    let carol = Peer::bare(config()).await;
    let _link = attach(&carol.node, &relay, &["fleet"]);
    routed(&carol.node, &fleet).await;
    for node in [bob, carol, relay] {
        node.shutdown().await;
    }
}

/// A read without a publisher where an untrusted media relay's announcements never enter the table fails with no route.
#[tokio::test]
#[traced_test]
async fn a_read_without_a_publisher_takes_no_relay_whose_routes_are_kept_out() {
    let areas = PeerAreas::default()
        .with_area(PeerArea::new(prefix("fleet")))
        .and_then(|areas| areas.with_reserved(prefix("admin")))
        .expect("apart from live");
    let config = NodeConfig::default()
        .with_peer_areas(areas)
        .expect("declares live");
    let relay = Peer::spawn().await;
    let bob = Peer::bare(config).await;
    let _link = attach(&bob.node, &relay, &[]);
    for path in ["fleet/x/cam", "admin/keys"] {
        for via in [Via::Relays, Via::Any] {
            let err = step(
                "bob reads the path without a publisher",
                bob.node.subscribe(path).via(via),
            )
            .await
            .expect_err("no media relay may serve the path");
            assert!(
                matches!(err, Error::NoRoute { .. }),
                "{path} {via:?}: {err:#}"
            );
        }
    }
    for node in [bob, relay] {
        node.shutdown().await;
    }
}

/// A node that does not declare `live` trusts no media relay for it.
#[tokio::test]
#[traced_test]
async fn a_node_without_live_trusts_no_relay_for_it() {
    let alice = SecretKey::generate().public();
    let path = format!("live/{alice}/cam");
    let relay = Peer::spawn().await;
    let _cam = publish(&relay.node, &path, Audience::Granted).expect("publish");
    let fleet = prefix("fleet");
    let areas = PeerAreas::new()
        .with_area(PeerArea::new(fleet.clone()))
        .expect("one area");
    let config = NodeConfig::default()
        .with_home_area(fleet)
        .and_then(|config| config.with_peer_areas(areas))
        .expect("the home first");
    let bob = Peer::bare(config).await;
    let link = attach(&bob.node, &relay, &[]);
    let err = step(
        "bob reads alice's path from relays",
        bob.node
            .subscribe(path.as_str())
            .from(alice)
            .via(Via::Relays),
    )
    .await
    .expect_err("no relay is trusted for live");
    assert!(matches!(err, Error::NoRoute { .. }), "{err:#}");
    // A read without a publisher takes any media relay.
    let read = step(
        "bob reads the path from any relay",
        bob.node.subscribe(path.as_str()).via(Via::Relays),
    )
    .await
    .expect("subscribe");
    assert_eq!(
        read.serving_link().map(|serving| serving.id),
        Some(link.id())
    );
    for node in [bob, relay] {
        node.shutdown().await;
    }
}

/// A trusted prefix the node cannot honour fails the attach.
#[tokio::test]
#[traced_test]
async fn attach_refuses_a_trusted_prefix_above_a_declaration_or_inside_a_whole_area() {
    let areas = studio_areas()
        .with_area(PeerArea::per_group(prefix("rooms")))
        .and_then(|areas| areas.with_reserved(prefix("admin")))
        .expect("apart");
    let node = Peer::bare(
        NodeConfig::default()
            .with_peer_areas(areas)
            .expect("declares live"),
    )
    .await;
    let alice = SecretKey::generate().public();
    let relay = || SecretKey::generate().public();
    for refused in [
        "studio".to_owned(),
        "admin/keys".to_owned(),
        format!("live/{alice}"),
        format!("studio/a/{alice}"),
    ] {
        let config = MediaRelayConfig::iroh(relay()).with_trusted_prefix(prefix(&refused));
        let err = node.node.attach_relay(config).expect_err(&refused);
        assert!(
            matches!(err, Error::InvalidTrustedPrefix { .. }),
            "{refused}: {err:#}"
        );
    }
    let config = MediaRelayConfig::iroh(relay()).with_trusted_prefix(Prefix::all());
    let err = node
        .node
        .attach_relay(config)
        .expect_err("the empty prefix");
    assert!(matches!(err, Error::InvalidTrustedPrefix { .. }), "{err:#}");
    for trusted in [
        "studio/a".to_owned(),
        "rooms".to_owned(),
        "rooms/abc".to_owned(),
        format!("rooms/abc/{alice}"),
        "elsewhere".to_owned(),
    ] {
        let config = MediaRelayConfig::iroh(relay()).with_trusted_prefix(prefix(&trusted));
        node.node.attach_relay(config).expect(&trusted);
    }
    node.shutdown().await;
}

/// A claim above a peer area, at an area's root, in a reserved prefix or in another peer's spot holds nothing.
///
/// A claim in the peer's own spot, its root included, or outside every
/// declaration holds, and covers the paths beneath it.
#[tokio::test]
#[traced_test]
async fn a_claim_above_a_peer_area_holds_nothing() {
    let areas = studio_areas()
        .with_reserved(prefix("admin"))
        .expect("apart");
    let bob = Peer::bare(
        NodeConfig::default()
            .with_peer_areas(areas)
            .expect("declares live"),
    )
    .await;
    let alice = Peer::bare(NodeConfig::default()).await;
    step("alice dials bob", alice.node.connect(bob.id()))
        .await
        .expect("a session");
    let session = step(
        "bob registers alice",
        common::session_with(&bob.node, alice.id()),
    )
    .await;
    let (own, other) = (alice.id(), SecretKey::generate().public());
    let claims = |paths: &[String]| -> Vec<_> {
        paths
            .iter()
            .map(|text| {
                let path = Path::new(text).expect("a path");
                claim(&bob.node, own, &path).expect("a claim")
            })
            .collect()
    };
    let refused = [
        "studio/main/hd".to_owned(),
        format!("studio/a/{own}/cam"),
        format!("live/{own}/cam"),
        format!("live/{other}/cam"),
        "admin/keys".to_owned(),
    ];

    let _nothing = claims(&[
        "studio".to_owned(),
        "live".to_owned(),
        "admin/keys".to_owned(),
        format!("live/{other}/cam"),
    ]);
    let grant = session.grant();
    for path in &refused {
        assert!(!grant.allows_publish(path), "{path}: {grant:?}");
    }

    let _held = claims(&[
        "elsewhere".to_owned(),
        format!("live/{own}"),
        format!("studio/a/{own}"),
    ]);
    let grant = session.grant();
    for path in [
        "elsewhere/main/hd".to_owned(),
        format!("live/{own}/cam"),
        format!("studio/a/{own}/cam"),
    ] {
        assert!(grant.allows_publish(&path), "{path}: {grant:?}");
    }
    for path in [
        "studio/main/hd".to_owned(),
        format!("live/{other}/cam"),
        "admin/keys".to_owned(),
    ] {
        assert!(!grant.allows_publish(&path), "{path}: {grant:?}");
    }
    for node in [alice, bob] {
        node.shutdown().await;
    }
}
