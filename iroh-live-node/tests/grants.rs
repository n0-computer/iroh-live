//! Grants and path claims: what a peer may publish into a node, and how a read widens its
//! publisher's grant to the path it reads.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use common::{
    Peer, announced, dial_refused, ends, eventually, has_session_with, publish, reading, routed,
    session_with, stays_pending, step,
};
use iroh::EndpointId;
use iroh_live_node::{
    Audience, Direction, Error, Grant, MediaRelayConfig, NodeConfig, PeerAreas, Session, Via,
    policy::{self, PeerRequest, Rejection},
    test_util::{claim, with_groups},
};
use moq_net::{Path, Prefix, Prefixes};
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

/// Returns a node whose default policy lets every peer subscribe and publish nothing.
async fn viewer() -> Peer {
    Peer::bare(NodeConfig::default()).await
}

/// Returns a node whose policy grants what `current` holds.
///
/// While `current` holds `None`, the policy grants [`common::own_paths`].
async fn switchable(current: Arc<Mutex<Option<Grant>>>) -> Peer {
    let policy = policy::from_fn(move |request: &PeerRequest| {
        let grant = current.lock().expect("poisoned").clone();
        Ok(grant.unwrap_or_else(|| common::own_paths(*request.peer())))
    });
    Peer::bare(NodeConfig::default().with_policy(policy)).await
}

/// Returns the grant `node`'s policy gave the peer of `session`, without its claims.
fn policy_grant(node: &Peer, session: &Session) -> Grant {
    node.node
        .decided_grant(session.peer())
        .unwrap_or_else(Grant::nothing)
}

/// Waits until `node` holds `grant` as the policy grant of `peer`.
async fn until_granted(node: &Peer, peer: EndpointId, grant: &Grant) {
    eventually("the policy grant changes", || {
        node.node.decided_grant(peer).as_ref() == Some(grant)
    })
    .await;
}

fn path_of(peer: &Peer, name: &str) -> Path {
    Path::new(&peer.path(name)).expect("path")
}

/// A viewer whose policy lets peers publish nothing still reads a peer's own path, by a claim.
#[tokio::test]
#[traced_test]
async fn a_default_viewer_reads_a_peers_own_path() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");

    let subscription = step("subscribe", bob.node.subscribe(publication.path()))
        .await
        .expect("the subscription claims alice's own path");
    reading(&subscription.broadcast()).await;
    let session = session_with(&bob.node, alice.id()).await;
    assert!(session.grant().allows_publish(publication.path().as_str()));

    drop(subscription);
    eventually("the claim goes with the subscription", || {
        !session.grant().allows_publish(publication.path().as_str())
    })
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
}

/// An ended subscription releases its claim, even while the application still holds it.
#[tokio::test]
#[traced_test]
async fn an_ended_subscription_gives_its_claim_back() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let path = publication.path().clone();
    let subscription = step("subscribe", bob.node.subscribe(&path))
        .await
        .expect("subscribe");
    let session = session_with(&bob.node, alice.id()).await;
    assert!(session.grant().allows_publish(path.as_str()));

    drop(publication);
    step("the read ends", subscription.closed()).await;
    eventually("the claim goes with the end", || {
        !session.grant().allows_publish(path.as_str())
    })
    .await;
    drop(subscription);

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A ticket outside peer areas resolves through the session grant, or by a claim on its path alone.
///
/// The grant lets alice publish `desk` for as long as the session runs. A
/// ticket for `elsewhere/cam` claims that path for her while the read lives,
/// and nothing beside it.
#[tokio::test]
#[traced_test]
async fn a_ticket_resolves_through_the_session_grant_or_its_claim() {
    let alice = Peer::spawn().await;
    let desk = Grant::publish_under("desk".parse::<Prefix>().expect("a prefix"));
    let bob = Peer::bare(NodeConfig::default().with_policy(policy::Open(desk))).await;
    let granted = publish(&alice.node, "desk/cam", Audience::Granted).expect("publish");
    let ticket = granted.publication.ticket();
    // No session with alice exists yet, so this read dials her.
    let _cold = step(
        "a cold ticket",
        bob.node.subscribe_ticket(&ticket).via(Via::Direct),
    )
    .await
    .expect("the session grant covers the path");
    let _by_path = step(
        "the path from alice",
        bob.node
            .subscribe(granted.publication.path())
            .from(alice.id())
            .via(Via::Direct),
    )
    .await
    .expect("the session grant covers the path");

    let ungranted = publish(&alice.node, "elsewhere/cam", Audience::Granted).expect("publish");
    let claimed = step(
        "an ungranted ticket",
        bob.node
            .subscribe_ticket(&ungranted.publication.ticket())
            .via(Via::Direct),
    )
    .await
    .expect("the read claims its path outside peer areas");
    reading(&claimed.broadcast()).await;
    let session = claimed.session().expect("a session");
    let grant = session.grant();
    assert!(grant.allows_publish("elsewhere/cam/hd"), "{grant:?}");
    for beside in ["elsewhere", "elsewhere/mic"] {
        assert!(!grant.allows_publish(beside), "{beside}: {grant:?}");
    }

    drop(claimed);
    eventually("the claim goes with the read", || {
        !session.grant().allows_publish("elsewhere/cam")
    })
    .await;
    assert!(
        session.grant().allows_publish("desk/mic"),
        "the session grant stays"
    );

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A ticket read from media relays only never reaches the ticket's peer, so it claims nothing.
#[tokio::test]
#[traced_test]
async fn a_ticket_read_from_relays_claims_nothing() {
    let alice = Peer::spawn().await;
    let relay = Peer::spawn().await;
    let bob = viewer().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let session = step("bob dials alice", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("a session");
    let _link = bob
        .node
        .attach_relay(MediaRelayConfig::iroh(relay.id()))
        .expect("attach");

    let ticket = publication.ticket();
    let read = tokio::spawn({
        let node = bob.node.clone();
        async move {
            let _ = node.subscribe_ticket(&ticket).via(Via::Relays).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !session.grant().allows_publish(publication.path().as_str()),
        "the relays-only ticket read claimed the path"
    );
    read.abort();

    alice.shutdown().await;
    relay.shutdown().await;
    bob.shutdown().await;
}

/// A read from a peer outside peer areas claims the path it reads for that peer, and nothing beside it.
///
/// The default policy lets alice publish nothing, so her announcement of
/// `spaces/board` reaches bob only while he reads it, and her `spaces/notes`
/// never does.
#[tokio::test]
#[traced_test]
async fn a_default_viewer_claims_the_path_it_reads_outside_peer_areas() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let board = Path::new("spaces/board").expect("path");
    let _board = publish(&alice.node, board.as_str(), Audience::Granted).expect("publish");
    let _notes = publish(&alice.node, "spaces/notes", Audience::Granted).expect("publish");
    let mut to_board = bob.node.route_table().announced();
    let mut to_notes = bob.node.route_table().announced();

    let subscription = step(
        "bob reads the board from alice",
        bob.node.subscribe(&board).from(alice.id()),
    )
    .await
    .expect("the read claims the path for alice");
    reading(&subscription.broadcast()).await;
    announced(&mut to_board, board.as_str()).await;
    let session = subscription.session().expect("a session");
    let grant = session.grant();
    assert!(grant.allows_publish("spaces/board/hd"), "{grant:?}");
    for beside in ["spaces", "spaces/notes"] {
        assert!(!grant.allows_publish(beside), "{beside}: {grant:?}");
    }
    stays_pending(
        "a path beside the claim reached bob",
        Duration::from_millis(500),
        announced(&mut to_notes, "spaces/notes"),
    )
    .await;

    drop(subscription);
    eventually("the claim goes with the read", || {
        !session.grant().allows_publish(board.as_str())
    })
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A default node takes no announcement it does not read, from a session it accepted or dialed.
#[tokio::test]
#[traced_test]
async fn a_default_node_takes_no_announcement_it_does_not_read() {
    let alice = Peer::spawn().await;
    let carol = Peer::spawn().await;
    let bob = viewer().await;
    let from_alice = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let from_carol = publish(&carol.node, carol.path("cam"), Audience::Granted).expect("publish");
    let mut to_alice = bob.node.route_table().announced();
    let mut to_carol = bob.node.route_table().announced();

    step("alice dials bob", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("connect");
    let accepted = step("bob accepts", session_with(&bob.node, alice.id())).await;
    let dialed = step("bob dials carol", bob.node.connect(carol.endpoint.addr()))
        .await
        .expect("connect");
    for session in [&accepted, &dialed] {
        assert!(session.grant().publish.is_empty(), "{:?}", session.grant());
    }
    stays_pending(
        "alice's broadcast reached bob unasked",
        Duration::from_millis(500),
        announced(&mut to_alice, from_alice.path().as_str()),
    )
    .await;
    stays_pending(
        "carol's broadcast reached bob unasked",
        Duration::from_millis(500),
        announced(&mut to_carol, from_carol.path().as_str()),
    )
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

/// Two nodes on the default config read each other over one session.
#[tokio::test]
#[traced_test]
async fn two_default_nodes_read_each_other() {
    let (alice, bob) = (viewer().await, viewer().await);
    let alice_cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let bob_cam = publish(&bob.node, bob.path("cam"), Audience::Granted).expect("publish");

    let at_bob = step("bob reads alice", bob.node.subscribe(alice_cam.path()))
        .await
        .expect("bob subscribes");
    let at_alice = step("alice reads bob", alice.node.subscribe(bob_cam.path()))
        .await
        .expect("alice subscribes");
    reading(&at_bob.broadcast()).await;
    reading(&at_alice.broadcast()).await;
    let session = at_bob.session().expect("a session");
    assert_eq!(
        session.grant().publish,
        Prefixes::from(
            alice_cam
                .path()
                .as_str()
                .parse::<Prefix>()
                .expect("a prefix")
        ),
        "alice may publish only what bob reads"
    );

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A read on a default node lets its publisher announce the path over a session the node accepted.
#[tokio::test]
#[traced_test]
async fn a_read_widens_a_session_bob_accepted() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let session = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("alice dials bob");
    assert_eq!(session.direction(), Direction::Dialed);
    // Alice's dial returns before bob registers his side, and a subscribe that
    // finds no session with alice dials one of its own.
    let accepted = step("bob accepts", session_with(&bob.node, alice.id())).await;
    assert_eq!(accepted.direction(), Direction::Accepted);
    assert!(!accepted.grant().allows_publish(publication.path().as_str()));

    let subscription = step("subscribe", bob.node.subscribe(publication.path()))
        .await
        .expect("subscribe over the accepted session");
    assert!(accepted.grant().allows_publish(publication.path().as_str()));
    reading(&subscription.broadcast()).await;
    assert_eq!(
        subscription.session().expect("a session").direction(),
        Direction::Accepted
    );

    drop(subscription);
    eventually("the grant narrows once the read ends", || {
        !accepted.grant().allows_publish(publication.path().as_str())
    })
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_forged_path_is_refused() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let areas = PeerAreas::default();

    for forged in [
        bob.path("cam"),
        "live/someone/cam".to_string(),
        format!(
            "live/{}/cam",
            data_encoding::BASE32_NOPAD
                .encode(alice.id().as_bytes())
                .to_ascii_lowercase()
        ),
    ] {
        assert!(!areas.owns_ungrouped_spot(&alice.id(), &forged), "{forged}");
    }
    // Alice's spot holds everything under `live/<alice>`, whatever ids the
    // rest of the path holds.
    for own in [
        format!("live/{}/{}/cam", alice.id(), bob.id()),
        format!("live/{}/{}", alice.id(), alice.id()),
    ] {
        assert!(areas.owns_ungrouped_spot(&alice.id(), &own), "{own}");
    }

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A grant of `live` still lets a peer announce only at its own spot there.
#[tokio::test]
#[traced_test]
async fn a_grant_of_the_live_area_never_lets_a_peer_forge_another() {
    let alice = Peer::bare(NodeConfig::default().with_policy(policy::Open(common::live()))).await;
    let (bob, carol) = (Peer::spawn().await, Peer::spawn().await);
    let forged = bob.path("cam");
    let _forged = publish(&carol.node, &forged, Audience::Granted).expect("publish");
    let err = step(
        "alice refuses carol's forged path",
        alice.node.subscribe(forged.as_str()).from(carol.id()),
    )
    .await
    .expect_err("carol may not announce bob's path to alice");
    assert!(matches!(err, Error::PublisherMismatch { .. }), "{err:#}");
    // The read refused before dialing, so check the grant of a session.
    let session = step(
        "alice dials carol",
        alice.node.connect(carol.endpoint.addr()),
    )
    .await
    .expect("a session with carol");
    assert!(
        !session.grant().allows_publish(forged.as_str()),
        "carol announces bob's path"
    );
    let own = carol.path("cam");
    let _own = publish(&carol.node, &own, Audience::Granted).expect("publish");
    step(
        "alice reads carol's own path",
        alice.node.subscribe(own.as_str()).from(carol.id()),
    )
    .await
    .expect("subscribe");
    for node in [alice, bob, carol] {
        node.shutdown().await;
    }
}

#[tokio::test]
#[traced_test]
async fn dropping_the_last_claim_narrows_the_grant_again() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let path = publication.path();

    let first = claim(&bob.node, alice.id(), path).expect("claim");
    let second = claim(&bob.node, alice.id(), path).expect("claim again");
    let subscription = step("subscribe", bob.node.subscribe(path))
        .await
        .expect("subscribe");
    let mut track = reading(&subscription.broadcast()).await;
    let session = subscription.session().expect("a session");
    assert!(session.grant().allows_publish(path.as_str()));

    drop(first);
    assert!(
        session.grant().allows_publish(path.as_str()),
        "one claim still holds the path"
    );
    drop(second);
    assert!(
        session.grant().allows_publish(path.as_str()),
        "the subscription's own claim still holds the path"
    );
    drop(subscription);
    assert!(!session.grant().allows_publish(path.as_str()));
    ends("the path left the grant", &mut track).await;

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_narrower_policy_grant_leaves_claimed_paths_alone() {
    let alice = Peer::spawn().await;
    let policy_grant = Arc::new(Mutex::new(Some(Grant::subscribe_only())));
    let bob = switchable(policy_grant.clone()).await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let path = publication.path();
    let session = step("dial", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("connect");

    let _claim = claim(&bob.node, alice.id(), path).expect("claim");
    *policy_grant.lock().expect("poisoned") = Some(Grant::nothing());
    bob.node.reauthorize(alice.id());
    until_granted(&bob, alice.id(), &Grant::nothing()).await;
    assert!(
        session.grant().allows_publish(path.as_str()),
        "a live claim survives a narrower base"
    );
    assert!(!session.grant().allows_publish("live/other"));

    alice.shutdown().await;
    bob.shutdown().await;
}

/// Returns the sessions of `node` with `peer`, waiting up to a second for two.
///
/// The accepted session of a simultaneous dial registers a moment after the
/// dialed one.
async fn two_sessions_with(node: &iroh_live_node::Node, peer: iroh::EndpointId) -> Vec<Session> {
    let mut sessions = node.sessions();
    let with_peer = |all: Vec<Session>| -> Vec<Session> {
        all.into_iter()
            .filter(|listed| listed.peer() == peer)
            .collect()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let current = with_peer(sessions.get());
        if current.len() >= 2 {
            return current;
        }
        match tokio::time::timeout_at(deadline, sessions.updated()).await {
            Ok(Ok(_)) => {}
            _ => return current,
        }
    }
}

#[tokio::test]
#[traced_test]
async fn reauthorize_decides_every_session_of_the_peer() {
    // A simultaneous dial leaves two sessions with one peer on at least one
    // side almost every time. Try a few pairs until one does.
    const PAIRS: usize = 8;
    for _ in 0..PAIRS {
        let alice_grant = Arc::new(Mutex::new(None));
        let bob_grant = Arc::new(Mutex::new(None));
        let alice = switchable(alice_grant.clone()).await;
        let bob = switchable(bob_grant.clone()).await;
        let (at_alice, at_bob) = step("both dial at once", async {
            tokio::join!(
                alice.node.connect(bob.endpoint.addr()),
                bob.node.connect(alice.endpoint.addr()),
            )
        })
        .await;
        at_alice.expect("alice's dial failed");
        at_bob.expect("bob's dial failed");

        let mut checked = false;
        for (node, peer, policy_grant) in [(&alice, &bob, &alice_grant), (&bob, &alice, &bob_grant)]
        {
            let with_peer = two_sessions_with(&node.node, peer.id()).await;
            let [first, second] = with_peer.as_slice() else {
                continue;
            };
            assert_eq!(first.grant(), common::own_paths(peer.id()));
            assert_eq!(first.grant(), second.grant());

            let studio = Grant::subscribe_only()
                .with_publish_prefix("studio")
                .expect("a prefix");
            for grant in [Grant::nothing(), studio] {
                *policy_grant.lock().expect("poisoned") = Some(grant.clone());
                node.node.reauthorize(peer.id());
                eventually("both sessions take the new grant", || {
                    first.grant() == grant && second.grant() == grant
                })
                .await;
            }
            checked = true;
        }

        alice.shutdown().await;
        bob.shutdown().await;
        if checked {
            return;
        }
    }
    panic!("no simultaneous dial in {PAIRS} pairs left two sessions with one peer");
}

#[tokio::test]
#[traced_test]
async fn a_peer_holds_a_bounded_number_of_claims() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;

    let claims: Vec<_> = (0..64)
        .map(|n| {
            claim(&bob.node, alice.id(), &path_of(&alice, &format!("cam{n}")))
                .expect("within the limit")
        })
        .collect();
    let err =
        claim(&bob.node, alice.id(), &path_of(&alice, "one-too-many")).expect_err("over the limit");
    assert!(matches!(err, Error::NotGranted { .. }), "{err:#}");
    drop(claims);
    claim(&bob.node, alice.id(), &path_of(&alice, "one-too-many")).expect("room again");

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_claim_stays_on_its_peers_links() {
    let alice = Peer::spawn().await;
    let carol = Peer::spawn().await;
    let bob = viewer().await;
    let with_alice = step("dial", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("connect");
    let with_carol = step("dial", bob.node.connect(carol.endpoint.addr()))
        .await
        .expect("connect");

    let path = path_of(&alice, "cam");
    let _claim = claim(&bob.node, alice.id(), &path).expect("claim");
    assert!(with_alice.grant().allows_publish(path.as_str()));
    assert_eq!(with_carol.grant(), policy_grant(&bob, &with_carol));

    alice.shutdown().await;
    carol.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn concurrent_claims_all_land() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let session = step("dial", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("connect");

    let tasks: Vec<_> = (0..8)
        .map(|n| {
            let node = bob.node.clone();
            let (peer, path) = (alice.id(), path_of(&alice, &format!("cam{n}")));
            tokio::spawn(async move { claim(&node, peer, &path).expect("claim") })
        })
        .collect();
    let mut claims = Vec::new();
    for task in tasks {
        claims.push(task.await.expect("task"));
    }
    for n in 0..8 {
        let path = path_of(&alice, &format!("cam{n}"));
        assert!(session.grant().allows_publish(path.as_str()), "cam{n}");
    }
    drop(claims);
    assert_eq!(session.grant(), policy_grant(&bob, &session));

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn claims_are_capped_by_bytes_and_repeats_are_free() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;

    let long = |n: usize| {
        let name = format!("{n}{}", "x".repeat(3000));
        path_of(&alice, &name)
    };
    let held: Vec<_> = (0..5)
        .map(|n| claim(&bob.node, alice.id(), &long(n)).expect("room"))
        .collect();
    let err = claim(&bob.node, alice.id(), &long(5)).expect_err("over 16 KiB");
    assert!(matches!(err, Error::NotGranted { .. }), "{err:#}");
    claim(&bob.node, alice.id(), &long(0)).expect("a held path repeats freely");
    drop(held);

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_forged_claim_reaches_nothing() {
    let alice = Peer::spawn().await;
    let mallory = Peer::spawn().await;
    let bob = viewer().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let mut announces = bob.node.route_table().announced();

    // A read that names mallory as the publisher of alice's path claims nothing for her.
    let err = step(
        "a forged read",
        bob.node.subscribe(publication.path()).from(mallory.id()),
    )
    .await
    .expect_err("alice's path is not mallory's");
    assert!(matches!(err, Error::PublisherMismatch { .. }), "{err:#}");
    let session = step("dial", bob.node.connect(mallory.endpoint.addr()))
        .await
        .expect("bob dials mallory");
    let forged = publish(&mallory.node, alice.path("cam"), Audience::Granted);
    drop(forged);
    stays_pending(
        "nothing reaches bob's table",
        Duration::from_millis(500),
        announced(&mut announces, publication.path().as_str()),
    )
    .await;
    assert_eq!(session.grant(), policy_grant(&bob, &session));

    alice.shutdown().await;
    mallory.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_default_viewer_subscribes_to_a_ticket() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let ticket = publication.ticket();
    assert_eq!(ticket.publisher(), alice.id());

    let subscription = step("subscribe", bob.node.subscribe_ticket(&ticket))
        .await
        .expect("a ticket subscribe needs no grant");
    reading(&subscription.broadcast()).await;

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_ticket_subscription_releases_its_claim_on_drop() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let subscription = step(
        "subscribe",
        bob.node.subscribe_ticket(&publication.ticket()),
    )
    .await
    .expect("subscribe");
    let session = subscription.session().expect("a session");
    let clone = subscription.clone();
    assert_ne!(session.grant(), policy_grant(&bob, &session));

    drop(subscription);
    assert_ne!(
        session.grant(),
        policy_grant(&bob, &session),
        "a clone holds it"
    );
    drop(clone);
    assert_eq!(session.grant(), policy_grant(&bob, &session));

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_cancelled_ticket_subscribe_releases_its_claim() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let session = step("dial", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("connect");
    let ticket = iroh_live_node::BroadcastTicket::at(alice.id(), path_of(&alice, "never"));

    let waited = tokio::time::timeout(
        Duration::from_millis(500),
        bob.node.subscribe_ticket(&ticket),
    )
    .await;
    assert!(waited.is_err(), "nothing is published at the path");
    assert_eq!(session.grant(), policy_grant(&bob, &session));

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A claim on a path the grant already covers survives when the grant narrows.
#[tokio::test]
#[traced_test]
async fn a_covered_claim_survives_a_narrower_grant() {
    let alice = Peer::spawn().await;
    let current = Arc::new(Mutex::new(None));
    let bob = switchable(current.clone()).await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    // A session first, so the claim finds the covering grant.
    step("bob dials alice", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("connect");
    let own = common::own_paths(alice.id());
    until_granted(&bob, alice.id(), &own).await;

    let subscription = step(
        "subscribe",
        bob.node.subscribe_ticket(&publication.ticket()),
    )
    .await
    .expect("subscribe");
    let session = subscription.session().expect("a session");
    let path = alice.path("cam");
    assert!(
        policy_grant(&bob, &session).allows_publish(&path),
        "covered"
    );

    *current.lock().expect("poisoned") = Some(Grant::subscribe_only());
    bob.node.reauthorize(alice.id());
    until_granted(&bob, alice.id(), &Grant::subscribe_only()).await;
    assert!(
        session.grant().allows_publish(&path),
        "the claim keeps the ticket's path"
    );

    drop(subscription);
    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_covered_ticket_widens_nothing() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");

    let subscription = step(
        "subscribe",
        bob.node.subscribe_ticket(&publication.ticket()),
    )
    .await
    .expect("subscribe");
    let session = subscription.session().expect("a session");
    assert_eq!(session.grant(), policy_grant(&bob, &session));

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn an_own_ticket_resolves_locally() {
    let alice = Peer::spawn().await;
    let publication = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");

    let subscription = step(
        "subscribe",
        alice.node.subscribe_ticket(&publication.ticket()),
    )
    .await
    .expect("subscribe");
    assert!(subscription.session().is_none(), "no session with oneself");
    reading(&subscription.broadcast()).await;

    alice.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_forged_ticket_fails_publisher_mismatch() {
    let alice = Peer::spawn().await;
    let mallory = Peer::spawn().await;
    let bob = viewer().await;
    let forged = iroh_live_node::BroadcastTicket::at(mallory.id(), path_of(&alice, "cam"));

    let err = step("subscribe", bob.node.subscribe_ticket(&forged))
        .await
        .expect_err("mallory does not own the path");
    assert!(matches!(err, Error::PublisherMismatch { .. }), "{err:#}");

    alice.shutdown().await;
    mallory.shutdown().await;
    bob.shutdown().await;
}

/// Returns a node whose policy rejects `banned` and lets everyone else subscribe.
async fn rejecting(banned: iroh::EndpointId) -> Peer {
    Peer::bare(
        NodeConfig::default().with_policy(policy::from_fn(move |request: &PeerRequest| {
            if *request.peer() == banned {
                Err(Rejection::new("banned"))
            } else {
                Ok(Grant::subscribe_only())
            }
        })),
    )
    .await
}

#[tokio::test]
#[traced_test]
async fn a_policy_rejection_refuses_an_accept_and_fails_a_dial() {
    let mallory = Peer::spawn().await;
    let bob = rejecting(mallory.id()).await;

    dial_refused(step("mallory dials", mallory.node.connect(bob.endpoint.addr())).await).await;
    assert!(!has_session_with(&bob.node, mallory.id()));

    let err = step("bob dials", bob.node.connect(mallory.endpoint.addr()))
        .await
        .expect_err("bob's own policy rejects mallory");
    let Error::Rejected { source, .. } = &err else {
        panic!("not a rejection: {err:#}");
    };
    assert_eq!(source.reason(), "banned");
    assert!(
        !has_session_with(&mallory.node, bob.id()),
        "the dial never reached mallory"
    );

    // Others still get in.
    let carol = Peer::spawn().await;
    step("carol dials", carol.node.connect(bob.endpoint.addr()))
        .await
        .expect("carol is admitted");
    step("the session registers", session_with(&bob.node, carol.id())).await;

    mallory.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_policy_grant_holds_in_both_directions() {
    let fleet = |peer: &iroh::EndpointId| -> Grant {
        Grant::publish_under(
            format!("fleet/{peer}")
                .parse::<moq_net::Prefix>()
                .expect("prefix"),
        )
    };
    let alice = Peer::bare(NodeConfig::default().with_policy(policy::from_fn(
        move |request: &PeerRequest| Ok(fleet(request.peer())),
    )))
    .await;
    let bob = Peer::spawn().await;
    let carol = Peer::spawn().await;
    let bob_cam = publish(
        &bob.node,
        format!("fleet/{}/cam", bob.id()),
        Audience::Granted,
    )
    .expect("publish");
    let carol_cam = publish(
        &carol.node,
        format!("fleet/{}/cam", carol.id()),
        Audience::Granted,
    )
    .expect("publish");

    // Alice dials bob: her policy decides the dialed session.
    let from_bob = step(
        "alice dials bob",
        alice.node.subscribe(bob_cam.path()).from(bob.id()),
    )
    .await
    .expect("the policy lets bob publish under fleet");
    let session = from_bob.session().expect("a session");
    assert_eq!(session.direction(), Direction::Dialed);
    assert_eq!(session.grant(), fleet(&bob.id()));
    assert_eq!(alice.node.decided_grant(bob.id()), Some(fleet(&bob.id())));
    reading(&from_bob.broadcast()).await;

    // Carol dials alice: the same policy decides the accepted session.
    step(
        "carol dials alice",
        carol.node.connect(alice.endpoint.addr()),
    )
    .await
    .expect("carol connects");
    let accepted = step(
        "the session registers",
        session_with(&alice.node, carol.id()),
    )
    .await;
    assert_eq!(accepted.direction(), Direction::Accepted);
    assert_eq!(accepted.grant(), fleet(&carol.id()));
    assert_eq!(
        alice.node.decided_grant(carol.id()),
        Some(fleet(&carol.id()))
    );
    let from_carol = step(
        "alice subscribes over the accepted session",
        alice.node.subscribe(carol_cam.path()).from(carol.id()),
    )
    .await
    .expect("the policy lets carol publish under fleet");
    assert_eq!(
        from_carol.session().expect("a session").direction(),
        Direction::Accepted
    );
    reading(&from_carol.broadcast()).await;

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_claim_after_shutdown_fails() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    bob.node.shutdown().await;

    let err = claim(&bob.node, alice.id(), &path_of(&alice, "cam")).expect_err("shut down");
    assert!(matches!(err, Error::ShutDown { .. }), "{err:#}");

    alice.shutdown().await;
    bob.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_claim_on_the_nodes_own_path_widens_nothing() {
    let alice = Peer::spawn().await;
    let bob = viewer().await;
    let session = step("dial", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("connect");

    let path = path_of(&bob, "cam");
    let _claim = claim(&bob.node, bob.id(), &path).expect("a no-op claim");
    assert!(!session.grant().allows_publish(path.as_str()));
    assert_eq!(session.grant(), policy_grant(&bob, &session));

    alice.shutdown().await;
    bob.shutdown().await;
}

/// Returns a node whose policy lets every peer publish under `board`, a path no peer owns.
async fn board_viewer() -> Peer {
    let board = Grant::publish_under("board".parse::<Prefix>().expect("a prefix"));
    Peer::bare(NodeConfig::default().with_policy(policy::Open(board))).await
}

/// A read the builder cannot serve fails before it dials anyone.
#[tokio::test]
#[traced_test]
async fn a_read_that_cannot_be_served_fails_at_once() {
    let alice = Peer::spawn().await;
    let board = Grant::publish_under("board".parse::<Prefix>().expect("a prefix"));
    let carol = Peer::bare(with_groups(
        NodeConfig::default().with_policy(policy::Open(board)),
    ))
    .await;
    let (bob, mallory) = (
        iroh::SecretKey::generate().public(),
        iroh::SecretKey::generate().public(),
    );
    let group = carol.node.peer_group("groups/party").expect("a peer group");
    group.set_members([bob]);
    let member = group.path_for(bob, "cam").expect("a path");
    let board = Path::new("board/cam").expect("a path");
    let ticket = iroh_live_node::BroadcastTicket::at(alice.id(), board.clone());
    // An attached media relay, which may serve none of these reads.
    let _link = carol
        .node
        .attach_relay(MediaRelayConfig::iroh(iroh::SecretKey::generate().public()))
        .expect("attach");

    let node = &carol.node;
    let refused = [
        (
            "a publisher other than the owner",
            node.subscribe(path_of(&alice, "cam")).from(mallory),
        ),
        (
            "a direct read without a publisher",
            node.subscribe("elsewhere/cam").via(Via::Direct),
        ),
        (
            "relays only outside peer areas, from a named peer, with no trusted media relay",
            node.subscribe(&board).from(alice.id()).via(Via::Relays),
        ),
        (
            "relays only on a ticket outside peer areas, with no trusted media relay",
            node.subscribe_ticket(&ticket).via(Via::Relays),
        ),
        (
            "relays only under a root, beside a media relay that may not serve it",
            node.subscribe(&member).via(Via::Relays),
        ),
        (
            "redial on a read over media relays only",
            node.subscribe(path_of(&alice, "cam"))
                .via(Via::Relays)
                .redial(),
        ),
        (
            "redial on a read without a publisher",
            node.subscribe(&board).redial(),
        ),
        (
            "redial on a read of this node's own path",
            node.subscribe(path_of(&carol, "cam")).redial(),
        ),
    ];
    for (what, read) in refused {
        let err = step(what, read).await.expect_err(what);
        let expected = match what {
            "a publisher other than the owner" => matches!(err, Error::PublisherMismatch { .. }),
            what if what.starts_with("redial") => matches!(err, Error::CannotRedial { .. }),
            _ => matches!(err, Error::NoRoute { .. }),
        };
        assert!(expected, "{what}: {err:#}");
    }
    assert!(node.sessions().get().is_empty(), "a refused read dialed");

    alice.shutdown().await;
    carol.shutdown().await;
}

/// A read from alice of a path no peer owns, by `from` or by ticket, takes only her broadcast.
///
/// Bob, granted the path too, publishes there first, and his route is in
/// carol's table before she reads. The read never takes it: not at first,
/// and not once alice's session ends while bob's route remains.
async fn reads_only_alice(by_ticket: bool) {
    let (alice, bob, carol) = (
        Peer::spawn().await,
        Peer::spawn().await,
        board_viewer().await,
    );
    let _bobs =
        common::publish_from(&bob.node, "board/cam", Audience::Granted, 0).expect("publish");
    step("carol dials bob", carol.node.connect(bob.endpoint.addr()))
        .await
        .expect("a session");
    routed(&carol.node, "board/cam").await;
    const ALICE: u64 = 1 << 40;
    let alices =
        common::publish_from(&alice.node, "board/cam", Audience::Granted, ALICE).expect("publish");

    let read = if by_ticket {
        step("subscribe", carol.node.subscribe_ticket(&alices.ticket())).await
    } else {
        step(
            "subscribe",
            carol.node.subscribe("board/cam").from(alice.id()),
        )
        .await
    }
    .expect("alice serves the path");
    assert_eq!(read.session().map(|s| s.peer()), Some(alice.id()));
    assert!(common::read_counter(&read.broadcast()).await >= ALICE);

    alice.shutdown().await;
    step("the read ends with alice", read.closed()).await;
    assert!(
        read.session().is_none_or(|s| s.peer() != bob.id()),
        "the read moved to bob"
    );

    bob.shutdown().await;
    carol.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_read_from_a_peer_on_an_unowned_path_takes_no_other_publisher() {
    reads_only_alice(false).await;
}

#[tokio::test]
#[traced_test]
async fn a_ticket_for_an_unowned_path_takes_no_other_publisher() {
    reads_only_alice(true).await;
}

/// A read from the owner of a path may still come through a consuming media relay.
#[tokio::test]
#[traced_test]
async fn a_read_from_the_owner_still_takes_a_media_relays_route() {
    let relay = Peer::spawn().await;
    let carol = viewer().await;
    // Alice is never online: only the media relay serves her path.
    let alice = iroh::SecretKey::generate().public();
    let path = format!("live/{alice}/cam");
    let _relayed = publish(&relay.node, &path, Audience::Granted).expect("publish");
    let _link = carol
        .node
        .attach_relay(MediaRelayConfig::iroh(relay.id()))
        .expect("attach");
    routed(&carol.node, &path).await;

    let read = step("subscribe", carol.node.subscribe(path.as_str()).from(alice))
        .await
        .expect("the media relay serves alice's path");
    reading(&read.broadcast()).await;
    assert!(read.session().is_none(), "no direct session serves it");

    relay.shutdown().await;
    carol.shutdown().await;
}

/// A read of this node's own path takes only its own publication, never a media relay's copy.
#[tokio::test]
#[traced_test]
async fn a_read_from_this_node_never_takes_a_media_relays_copy() {
    let relay = Peer::spawn().await;
    let carol = viewer().await;
    let path = carol.path("cam");
    let _copy = publish(&relay.node, &path, Audience::Granted).expect("publish");
    let _link = carol
        .node
        .attach_relay(MediaRelayConfig::iroh(relay.id()))
        .expect("attach");
    routed(&carol.node, &path).await;

    let reads = [
        ("by the owner", carol.node.subscribe(path.as_str())),
        (
            "from carol",
            carol.node.subscribe(path.as_str()).from(carol.id()),
        ),
    ];
    for (what, read) in reads {
        let err = step(what, read)
            .await
            .expect_err("only carol's own publication may serve the read");
        assert!(matches!(err, Error::NoRoute { .. }), "{what}: {err:#}");
    }

    relay.shutdown().await;
    carol.shutdown().await;
}

/// A read from media relays only retries a media relay whose first read failed.
#[tokio::test]
#[traced_test]
async fn a_relay_read_retries_a_relay_that_failed_once() {
    let relay = Peer::spawn().await;
    let carol = viewer().await;
    let alice = iroh::SecretKey::generate().public();
    let path = format!("live/{alice}/cam");
    let relayed = publish(&relay.node, &path, Audience::Granted).expect("publish");
    // The relay refuses the first listing of the broadcast, then lists its tracks.
    let lister = relayed.broadcast().requests().lister().expect("a lister");
    let _refuse = n0_future::task::AbortOnDropHandle::new(tokio::spawn(async move {
        if kio::wait(|waiter| lister.poll_wanted(waiter)).await.is_ok() {
            lister.abort(moq_net::Error::Stream(moq_net::StreamError::Internal));
            lister.synced();
        }
        std::future::pending::<()>().await;
    }));
    let _link = carol
        .node
        .attach_relay(MediaRelayConfig::iroh(relay.id()))
        .expect("attach");
    routed(&carol.node, &path).await;

    let read = step(
        "subscribe",
        carol.node.subscribe(path.as_str()).via(Via::Relays),
    )
    .await
    .expect("the media relay serves the path on a later read");
    reading(&read.broadcast()).await;

    relay.shutdown().await;
    carol.shutdown().await;
}
