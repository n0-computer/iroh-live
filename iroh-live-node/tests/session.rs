//! Session lifecycle over real QUIC connections between two iroh endpoints.

mod common;

use std::time::Duration;

use common::{
    Peer, TIMEOUT, TestBroadcast, announced, eventually, origin, publish, read_counter, routed,
    session_with, stays_pending, step, subscription,
};
use iroh_live_node::{
    Audience, Direction, Error, Grant, NodeConfig, PeerArea, PeerAreas, Session, Via,
    policy::{self, Policy as _},
    test_util,
};
use moq_ext_access::policy::{JwtVerifier, Verify};
use moq_net::{
    SessionError, broadcast,
    origin::{self as moq_origin, RouteOptions},
};
use n0_future::StreamExt;
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

/// Two connects to one peer share a session.
#[tokio::test]
#[traced_test]
async fn connecting_twice_to_a_peer_reuses_the_session() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;

    let first = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    let second = step("second dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("the second dial failed");

    assert_eq!(first, second, "the second connect opened a second session");
    assert_eq!(
        first.connection().stable_id(),
        second.connection().stable_id()
    );

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A connect right after a close dials anew.
#[tokio::test]
#[traced_test]
async fn a_connect_after_a_close_dials_anew() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;

    let first = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    first.close(SessionError::Cancel.into());
    let second = step("dial again", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("the second dial failed");
    assert_ne!(first, second, "connect handed out the session being closed");
    assert!(second.connection().close_reason().is_none());

    alice.shutdown().await;
    bob.shutdown().await;
}

/// Concurrent calls for one peer coalesce onto a single dial.
#[tokio::test]
#[traced_test]
async fn concurrent_connects_to_a_peer_share_one_dial() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;

    let addr = bob.endpoint.addr();
    let (first, second) = step(
        "concurrent dials",
        n0_future::future::zip(alice.node.connect(addr.clone()), alice.node.connect(addr)),
    )
    .await;
    let first = first.expect("failed to dial");
    let second = second.expect("the concurrent dial failed");
    assert_eq!(
        first.connection().stable_id(),
        second.connection().stable_id(),
        "two concurrent connects opened two connections",
    );

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A session's connection lists the network paths to the peer, one of them selected.
#[tokio::test]
#[traced_test]
async fn a_session_connection_lists_its_paths() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;

    let session = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    let paths = session.connection().paths();
    assert!(!paths.is_empty(), "an open session has no path");
    assert!(
        paths.iter().any(|path| path.is_selected()),
        "no path is selected"
    );

    let summary = session.network_paths();
    assert_eq!(summary.len(), paths.len());
    assert!(summary[0].selected, "the selected path is not first");
    assert_eq!(
        summary.iter().filter(|path| path.selected).count(),
        1,
        "not exactly one path is selected"
    );
    let mut ids: Vec<_> = summary.iter().map(|path| path.id).collect();
    let mut expected: Vec<_> = paths.iter().map(|path| path.id()).collect();
    ids.sort();
    expected.sort();
    assert_eq!(ids, expected, "the summaries are not of the open paths");

    alice.shutdown().await;
    bob.shutdown().await;
}

/// The accepting side sees its session in `sessions()`.
#[tokio::test]
#[traced_test]
async fn an_accepted_session_appears_in_sessions() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;

    let mut sessions = bob.node.sessions();
    let dialed = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");

    let accepted = step("the accepted session", async {
        loop {
            if let Some(session) = sessions.get().into_iter().next() {
                return session;
            }
            sessions.updated().await.expect("node gone");
        }
    })
    .await;

    assert_eq!(accepted.peer(), alice.id());
    assert_eq!(dialed.direction(), Direction::Dialed);
    assert_eq!(accepted.direction(), Direction::Accepted);

    // Closing it removes it again.
    accepted.close(SessionError::Cancel.into());
    step("the session leaves the list", async {
        while !sessions.get().is_empty() {
            sessions.updated().await.expect("node gone");
        }
    })
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
}

/// `accepted()` yields accepted sessions once each, never a dialed one, and ends at shutdown.
#[tokio::test]
#[traced_test]
async fn accepted_yields_each_accepted_session_once() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let carol = Peer::spawn().await;
    let dave = Peer::spawn().await;

    step("alice dials", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    step(
        "bob lists alice",
        common::session_with(&bob.node, alice.id()),
    )
    .await;
    let mut accepted = bob.node.accepted();
    let first = step("the open session", accepted.next())
        .await
        .expect("the stream ended");
    assert_eq!(first.peer(), alice.id());

    // A session bob dials is not an accepted one.
    step("bob dials dave", bob.node.connect(dave.endpoint.addr()))
        .await
        .expect("failed to dial");
    step("carol dials", carol.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    let second = step("the new session", accepted.next())
        .await
        .expect("the stream ended");
    assert_eq!(second.peer(), carol.id(), "yielded {second:?}");
    assert_eq!(second.direction(), Direction::Accepted);

    bob.node.shutdown().await;
    let end = step("the end of the stream", accepted.next()).await;
    assert!(end.is_none(), "yielded {end:?} after shutdown");

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
    dave.shutdown().await;
}

/// Shutting the transport down closes its sessions and opens no more.
#[tokio::test]
#[traced_test]
async fn shutdown_closes_sessions_and_refuses_new_ones() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let bob_addr = bob.endpoint.addr();

    let session = step("dial", alice.node.connect(bob_addr.clone()))
        .await
        .expect("failed to dial");

    alice.node.shutdown().await;

    tokio::time::timeout(TIMEOUT, session.closed())
        .await
        .expect("the session did not close when the transport shut down");

    let err = step("connecting after shutdown", alice.node.connect(bob_addr))
        .await
        .expect_err("connecting after shutdown should fail");
    assert!(matches!(err, Error::ShutDown { .. }), "{err:#}");
    assert!(
        alice.node.sessions().get().is_empty(),
        "no session survives shutdown"
    );

    alice.shutdown().await;
    bob.shutdown().await;
}

/// The peer of a closed session sees the code it was closed with.
#[tokio::test]
#[traced_test]
async fn the_peer_sees_the_close_code() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;

    let mut sessions = bob.node.sessions();
    let dialed = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    let accepted = step("the accepted session", async {
        loop {
            if let Some(session) = sessions.get().into_iter().next() {
                return session;
            }
            sessions.updated().await.expect("node gone");
        }
    })
    .await;

    dialed.close(SessionError::App(7).into());
    let err = step("the peer sees the close", accepted.closed()).await;
    let Error::SessionClosed { source, .. } = &err else {
        panic!("expected SessionClosed, got {err:#}");
    };
    assert!(
        matches!(source, moq_net::Error::Session(SessionError::App(7))),
        "{source:?}"
    );

    alice.shutdown().await;
    bob.shutdown().await;
}

/// Two nodes that dial each other at once each end up with a usable session.
///
/// Both dials may complete, which leaves each side with two sessions to the
/// other. `connect` then hands out the same one every time, and paths resolve
/// in both directions. Whether the dials collide depends on timing, so the
/// test runs a few pairs and reports how many did.
#[tokio::test]
#[traced_test]
async fn a_simultaneous_dial_leaves_both_sides_a_usable_session() {
    const PAIRS: usize = 3;
    let mut collided = 0;
    for _ in 0..PAIRS {
        let alice = Peer::spawn().await;
        let bob = Peer::spawn().await;
        let _alice_cam =
            publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
        let _bob_cam = publish(&bob.node, bob.path("cam"), Audience::Granted).expect("publish");

        let (at_alice, at_bob) = step("both dial at once", async {
            tokio::join!(
                alice.node.connect(bob.endpoint.addr()),
                bob.node.connect(alice.endpoint.addr()),
            )
        })
        .await;
        let at_alice = at_alice.expect("alice's dial failed");
        let at_bob = at_bob.expect("bob's dial failed");
        assert_eq!(at_alice.peer(), bob.id());
        assert_eq!(at_bob.peer(), alice.id());

        for (node, peer, session) in [(&alice, &bob, &at_alice), (&bob, &alice, &at_bob)] {
            let again = step("connect again", node.node.connect(peer.endpoint.addr()))
                .await
                .expect("the second connect failed");
            assert_eq!(&again, session, "connect handed out another session");
            let with_peer: Vec<_> = node
                .node
                .sessions()
                .get()
                .into_iter()
                .filter(|listed| listed.peer() == peer.id())
                .collect();
            assert!(
                (1..=2).contains(&with_peer.len()),
                "{} sessions with one peer",
                with_peer.len()
            );
            assert!(
                with_peer
                    .iter()
                    .all(|listed| listed.connection().close_reason().is_none()),
                "a session with the peer closed"
            );
            if with_peer.len() == 2 {
                collided += 1;
            }
        }

        let from_alice = step(
            "bob subscribes to alice",
            bob.node.subscribe(alice.path("cam")),
        )
        .await
        .expect("bob's subscribe failed");
        read_counter(&from_alice.broadcast()).await;
        let from_bob = step(
            "alice subscribes to bob",
            alice.node.subscribe(bob.path("cam")),
        )
        .await
        .expect("alice's subscribe failed");
        read_counter(&from_bob.broadcast()).await;

        alice.shutdown().await;
        bob.shutdown().await;
    }
    eprintln!("{collided} of {} sides saw two sessions", PAIRS * 2);
}

/// How long a test waits to see that something does not happen.
const QUIET: Duration = Duration::from_secs(2);

/// A client that dials a node sees the node's own publications, never a peer's.
///
/// moq-lite-07 carries routes learned from other peers only from an origin that
/// proxies. The node's route table does not, and every session is served the
/// table's local view, which hides learned routes either way. So a broadcast
/// bob reads from alice reaches bob's table but not the client.
#[tokio::test]
#[traced_test]
async fn a_client_sees_only_the_nodes_own_publications() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let carol = Peer::spawn().await;
    let alice_cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let bob_cam = publish(&bob.node, bob.path("cam"), Audience::Granted).expect("publish");
    step("alice connects", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("alice's dial failed");
    // Bob reads alice's broadcast, so his table holds a live route to it.
    let subscribed = step(
        "bob subscribes to alice",
        bob.node.subscribe(alice_cam.path()),
    )
    .await
    .expect("bob's subscribe failed");
    read_counter(&subscribed.broadcast()).await;

    let connection = step(
        "carol dials bob",
        carol
            .endpoint
            .connect(bob.endpoint.addr(), iroh_live_node::ALPN),
    )
    .await
    .expect("carol's dial failed");
    let transport = moq_transport_iroh::Transport::new(connection).expect("a MoQ ALPN");
    let seen = origin(9);
    let mut announcements = seen.consume().announced();
    let (_session, driver) = step(
        "carol's handshake",
        moq_net::Client::new()
            .with_subscriber(seen.clone())
            .connect(moq_net::clock::Instant::now(), transport),
    )
    .await
    .expect("carol's handshake failed");
    let _driver = n0_future::task::AbortOnDropHandle::new(tokio::spawn(async move {
        moq_net::clock::run(driver).await;
    }));

    announced(&mut announcements, bob_cam.path().as_str()).await;
    stays_pending(
        "bob forwarded alice's route to carol",
        QUIET,
        announced(&mut announcements, alice_cam.path().as_str()),
    )
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

/// A direct read moves to another session with the publisher once its session ends.
///
/// A second session from alice's endpoint announces a broadcast of its own at
/// alice's path. moq-lite-07 hands the route table one route per path, so only
/// reading over the session tells the two apart. The read stays on the first
/// session while it lives, moves to the second when it ends, and ends with the
/// last. [`Subscription::broadcasts`](iroh_live_node::Subscription::broadcasts)
/// yields the same moves.
#[tokio::test]
#[traced_test]
async fn a_direct_read_moves_to_another_session_with_the_publisher() {
    const SECOND_FIRST: u64 = 1_000_000;
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let path = alice.path("cam");
    let _alice_cam = publish(&alice.node, &path, Audience::Granted).expect("publish");

    let first = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("alice's dial failed");
    eventually("bob lists the session", || sessions_with(&bob, &alice) == 1).await;
    let with_first = step("bob's session", session_with(&bob.node, alice.id())).await;

    let second_origin = origin(7);
    let second_route = second_origin
        .route(path.as_str(), RouteOptions::default())
        .expect("route");
    let _second_cam = TestBroadcast::writing(second_route.broadcast().clone(), SECOND_FIRST);
    let second = step(
        "second session",
        dial(
            &alice.endpoint,
            bob.endpoint.addr(),
            second_origin.consume(),
            origin(8),
        ),
    )
    .await;
    eventually("bob lists both sessions", || {
        sessions_with(&bob, &alice) == 2
    })
    .await;

    let direct = step(
        "bob reads alice directly",
        bob.node.subscribe(path.as_str()).via(Via::Direct),
    )
    .await
    .expect("the direct subscribe failed");
    assert_eq!(direct.session(), Some(with_first.clone()));
    for _ in 0..3 {
        let counter = read_counter(&direct.broadcast()).await;
        assert!(counter < SECOND_FIRST, "the first session read {counter}");
    }
    let mut broadcasts = direct.broadcasts();
    let now = step("the broadcast now", broadcasts.next())
        .await
        .expect("a broadcast");
    assert!(read_counter(&now).await < SECOND_FIRST);

    first.close(SessionError::Cancel.into());
    let moved = step("the broadcast after the move", broadcasts.next())
        .await
        .expect("the broadcasts ended instead of moving");
    let counter = read_counter(&moved).await;
    assert!(counter >= SECOND_FIRST, "the move read {counter}");
    step("the read moves to the second session", async {
        while try_read_counter(&direct.broadcast())
            .await
            .is_none_or(|counter| counter < SECOND_FIRST)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        direct
            .session()
            .is_some_and(|session| session != with_first)
    );

    drop(second);
    step("the read ends with the last session", direct.closed()).await;
    assert!(
        step("the broadcasts end", broadcasts.next())
            .await
            .is_none(),
        "the broadcasts went on after the read ended"
    );

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A peer that copies another's identity never feeds a session's subscription.
///
/// Carol, granted alice's path, announces it under alice's identity at a later
/// epoch, so bob's route table ranks her route first. Bob's session with
/// alice still resolves the path, reads only alice's broadcast, and ends with
/// the session.
#[tokio::test]
#[traced_test]
async fn a_session_never_reads_a_peer_copying_its_peers_identity() {
    const FORGED: u64 = 1_000_000;
    let alice = Peer::spawn().await;
    let bob = Peer::with_config(forgeable()).await;
    let carol = Peer::spawn().await;
    let path = alice.path("cam");
    let _alice_cam = publish(&alice.node, &path, Audience::Granted).expect("publish");
    let with_alice = step("bob dials alice", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("bob's dial failed");
    let identity = step(
        "alice's identity",
        alice.node.route_table().request(path.as_str(), None),
    )
    .await
    .expect("alice serves her path")
    .info()
    .identity
    .clone()
    .expect("an identity");

    let forger = origin(9);
    let forged = forger
        .route(
            path.as_str(),
            RouteOptions::default().with_identity(identity, u64::from(u32::MAX)),
        )
        .expect("route");
    let _forged = TestBroadcast::writing(forged.broadcast().clone(), FORGED);
    let _carol = step(
        "carol dials bob",
        dial(
            &carol.endpoint,
            bob.endpoint.addr(),
            forger.consume(),
            origin(10),
        ),
    )
    .await;
    step("bob's table serves the forgery", async {
        loop {
            if let Ok(served) = bob.node.route_table().request(path.as_str(), None).await
                && try_read_counter(&served).await.is_some_and(|n| n >= FORGED)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    let subscription = step(
        "bob reads alice directly",
        bob.node
            .subscribe(path.as_str())
            .from(alice.id())
            .via(Via::Direct),
    )
    .await
    .expect("the session's subscribe failed");
    for _ in 0..5 {
        let counter = read_counter(&subscription.broadcast()).await;
        assert!(counter < FORGED, "the session read the forgery: {counter}");
    }
    assert_eq!(
        subscription.session().map(|session| session.peer()),
        Some(alice.id())
    );

    with_alice.close(SessionError::Cancel.into());
    step(
        "the subscription ends with its session",
        subscription.closed(),
    )
    .await;
    assert!(
        try_read_counter(&subscription.broadcast()).await.is_none(),
        "the subscription read on after its session ended"
    );

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

/// An impostor announcing the path first does not end the wait for the peer.
///
/// Carol announces alice's path before alice publishes it. Bob's subscribe
/// over his session with alice waits on, and once alice publishes, reads her.
#[tokio::test]
#[traced_test]
async fn a_session_waits_for_its_peer_past_an_impostor_that_announced_first() {
    const FORGED: u64 = 1_000_000;
    let alice = Peer::spawn().await;
    let bob = Peer::with_config(forgeable()).await;
    let carol = Peer::spawn().await;
    let path = alice.path("cam");

    let forger = origin(9);
    let forged = forger
        .route(path.as_str(), RouteOptions::default())
        .expect("route");
    let _forged = TestBroadcast::writing(forged.broadcast().clone(), FORGED);
    let _carol = step(
        "carol dials bob",
        dial(
            &carol.endpoint,
            bob.endpoint.addr(),
            forger.consume(),
            origin(10),
        ),
    )
    .await;
    routed(&bob.node, path.as_str()).await;

    let _with_alice = step("bob dials alice", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("bob's dial failed");
    let subscribing = {
        let (node, path, alice) = (bob.node.clone(), path.clone(), alice.id());
        tokio::spawn(async move { node.subscribe(path).from(alice).via(Via::Direct).await })
    };
    tokio::time::sleep(QUIET).await;
    assert!(
        !subscribing.is_finished(),
        "the subscribe ended on carol's route"
    );

    let _alice_cam = publish(&alice.node, &path, Audience::Granted).expect("publish");
    let subscription = step("bob's subscribe resolves", subscribing)
        .await
        .expect("the subscribe task panicked")
        .expect("the subscribe failed");
    for _ in 0..3 {
        let counter = read_counter(&subscription.broadcast()).await;
        assert!(counter < FORGED, "the session read the forgery: {counter}");
    }

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

/// A peer that announces more paths than a peer session may hold loses the session.
///
/// A peer session holds at most 1,024 announcements, not moq's default of
/// 100,000, even for a peer the policy lets publish at all its own paths.
#[tokio::test]
#[traced_test]
async fn a_peer_past_the_announcement_limit_loses_its_session() {
    let alice = Peer::spawn().await;
    accepted_past_the_limit(&alice, 1_025).await;
    alice.shutdown().await;
}

/// A peer that announces more paths than a peer session may hold loses a session the node dialed too.
#[tokio::test]
#[traced_test]
async fn a_dialed_peer_past_the_announcement_limit_loses_its_session() {
    let alice = Peer::spawn().await;
    dialed_past_the_limit(&alice, 1_025).await;
    alice.shutdown().await;
}

/// The session limits of [`NodeConfig::with_session_limits`] bound accepted and dialed sessions alike.
#[tokio::test]
#[traced_test]
async fn session_limits_bound_accepted_and_dialed_sessions() {
    let mut limits = moq_net::session::Limits::default();
    limits.announces = 1;
    let config = NodeConfig::default()
        .with_policy(common::own_paths_policy())
        .with_session_limits(limits);
    let alice = Peer::with_config(config).await;
    accepted_past_the_limit(&alice, 2).await;
    dialed_past_the_limit(&alice, 2).await;
    alice.shutdown().await;
}

/// Waits until `node` closes the session of a peer that dials it and announces `count` paths at its spot.
async fn accepted_past_the_limit(node: &Peer, count: usize) {
    let carol = Peer::spawn().await;
    let published = origin(11);
    let _routes: Vec<_> = (0..count)
        .map(|n| {
            published
                .route(carol.path(&format!("cam{n}")), RouteOptions::default())
                .expect("route")
        })
        .collect();
    let raw = step(
        "carol dials the node",
        dial(
            &carol.endpoint,
            node.endpoint.addr(),
            published.consume(),
            origin(12),
        ),
    )
    .await;
    step("the node closes carol's session", raw.session.closed()).await;
    carol.shutdown().await;
}

/// Waits until `node` loses the session it dials to a peer that announces `count` paths at its spot.
async fn dialed_past_the_limit(node: &Peer, count: usize) {
    let carol = iroh::Endpoint::builder(iroh_live_node::MinimalPreset)
        .address_lookup(test_util::lookup().clone())
        .alpns(vec![iroh_live_node::ALPN.to_vec()])
        .bind()
        .await
        .expect("failed to bind endpoint");
    test_util::lookup().add_endpoint_info(carol.addr());
    let published = origin(13);
    let _routes: Vec<_> = (0..count)
        .map(|n| {
            published
                .route(
                    format!("live/{}/cam{n}", carol.id()),
                    RouteOptions::default(),
                )
                .expect("route")
        })
        .collect();
    let accepting = {
        let (carol, published) = (carol.clone(), published.consume());
        tokio::spawn(async move { accept(&carol, published).await })
    };
    let session = step("the node dials carol", node.node.connect(carol.addr()))
        .await
        .expect("the dial failed");
    let _raw = step("carol accepts", accepting)
        .await
        .expect("the accept task panicked");
    step("the node closes carol's session", session.closed()).await;
    carol.close().await;
}

/// A JWT names paths from the root, so a peer that dials a room with a token for `live` publishes in no room.
///
/// The node reads the path of every SETUP it accepts, so a client outside
/// any node may ask for a room's path.
#[tokio::test]
#[traced_test]
async fn a_jwt_dialed_at_a_room_publishes_in_no_room() {
    let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
    let keys = moq_auth::KeySet::new([std::sync::Arc::new(key)]).expect("one key");
    let live = moq_auth::Claims::default()
        .with_publish(["live".parse::<moq_auth::Prefix>().expect("a prefix")])
        .with_subscribe([moq_auth::Prefix::all()]);
    let token = keys.sign(&live).expect("signed");
    let config = NodeConfig::default()
        .with_policy(Verify::new(JwtVerifier::new(keys)))
        .with_peer_area(PeerArea::per_group("rooms".parse().expect("a prefix")))
        .expect("apart from live");
    let alice = Peer::bare(config).await;
    let bob = Peer::spawn().await;

    let client = moq_net::Client::new()
        .with_url(url::Url::parse("moqt://iroh/rooms/abc").expect("a valid URL"))
        .with_token(moq_ext_access::token::setup_token(&token));
    let _raw = step(
        "bob dials the room",
        dial_with(&bob.endpoint, alice.endpoint.addr(), client),
    )
    .await;
    let session = step("alice registers bob", session_with(&alice.node, bob.id())).await;
    assert_eq!(session.request().path(), "rooms/abc");
    let grant = session.grant();
    let bob_id = bob.id();
    assert!(
        grant.allows_publish(&format!("live/{bob_id}/cam")),
        "{grant:?}"
    );
    assert!(
        !grant.allows_publish(&format!("rooms/abc/{bob_id}/cam")),
        "{grant:?}"
    );
    assert!(grant.allows_subscribe("rooms/xyz/carol/cam"), "{grant:?}");

    alice.shutdown().await;
    bob.shutdown().await;
}

/// Returns the config of a node that lets any peer publish at another's live path.
///
/// Its only peer area lies at `elsewhere`, so `live` lies outside every peer
/// area, a grant of it stays whole, and an impostor's announcement reaches
/// the node's table.
fn forgeable() -> NodeConfig {
    let live = Grant::subscribe_only()
        .with_publish_prefix("live")
        .expect("a prefix");
    let elsewhere: moq_net::Prefix = "elsewhere".parse().expect("a prefix");
    let areas = PeerAreas::new()
        .with_area(PeerArea::new(elsewhere.clone()))
        .expect("one area");
    NodeConfig::default()
        .with_home_area(elsewhere)
        .and_then(|config| config.with_peer_areas(areas))
        .expect("the home first, then the declarations")
        .with_policy(policy::Open(live))
}

/// Returns how many sessions `node` lists with `peer`.
fn sessions_with(node: &Peer, peer: &Peer) -> usize {
    node.node
        .sessions()
        .get()
        .into_iter()
        .filter(|session: &Session| session.peer() == peer.id())
        .count()
}

/// A MoQ session and the task that drives it.
struct RawSession {
    session: moq_net::Session,
    _driver: n0_future::task::AbortOnDropHandle<()>,
}

/// Dials `peer` from `endpoint` outside any node.
///
/// The session publishes `publisher` and writes what the peer announces to
/// `subscriber`.
async fn dial(
    endpoint: &iroh::Endpoint,
    peer: iroh::EndpointAddr,
    publisher: moq_origin::Consumer,
    subscriber: moq_origin::Producer,
) -> RawSession {
    let client = moq_net::Client::new()
        .with_publisher(publisher)
        .with_subscriber(subscriber);
    dial_with(endpoint, peer, client).await
}

/// Dials `peer` from `endpoint` outside any node, as `client`.
async fn dial_with(
    endpoint: &iroh::Endpoint,
    peer: iroh::EndpointAddr,
    client: moq_net::Client,
) -> RawSession {
    let transport = moq_transport_iroh::Transport::connect(endpoint, peer)
        .await
        .expect("dial failed");
    let (session, driver) = client
        .connect(moq_net::clock::Instant::now(), transport)
        .await
        .expect("handshake failed");
    RawSession::driven(session, driver)
}

/// Accepts one MoQ session on `endpoint` outside any node, publishing `publisher`.
async fn accept(endpoint: &iroh::Endpoint, publisher: moq_origin::Consumer) -> RawSession {
    let connection = endpoint
        .accept()
        .await
        .expect("the endpoint closed")
        .await
        .expect("accept failed");
    let transport = moq_transport_iroh::Transport::new(connection).expect("the MoQ ALPN");
    let (session, driver) = moq_net::Server::new()
        .with_publisher(publisher)
        .accept(moq_net::clock::Instant::now(), transport)
        .await
        .expect("handshake failed");
    RawSession::driven(session, driver)
}

impl RawSession {
    /// Drives `session` on a task until the returned value drops.
    fn driven(session: moq_net::Session, driver: moq_net::Driver) -> Self {
        let driver = tokio::spawn(async move {
            moq_net::clock::run(driver).await;
        });
        Self {
            session,
            _driver: n0_future::task::AbortOnDropHandle::new(driver),
        }
    }
}

/// Reads one frame of the test track, or returns `None` if that fails.
async fn try_read_counter(broadcast: &broadcast::Consumer) -> Option<u64> {
    tokio::time::timeout(Duration::from_secs(1), async {
        let mut subscriber = broadcast
            .track("video")
            .ok()?
            .subscribe(subscription())
            .await
            .ok()?;
        loop {
            let mut group = subscriber.recv_group().await.ok()??;
            if let Some(frame) = group.read_frame().await.ok()? {
                let bytes: [u8; 8] = frame.payload[..].try_into().ok()?;
                return Some(u64::from_be_bytes(bytes));
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// A direct read ends once the publisher stops offering the path, while the session lives on.
#[tokio::test]
#[traced_test]
async fn a_direct_read_ends_once_the_publisher_withdraws_the_path() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let publication =
        publish(&alice.node, alice.path("cam"), Audience::peers([bob.id()])).expect("publish");

    let direct = step(
        "bob reads alice directly",
        bob.node
            .subscribe(publication.path())
            .from(alice.id())
            .via(Via::Direct),
    )
    .await
    .expect("the direct subscribe failed");
    read_counter(&direct.broadcast()).await;

    publication
        .set_audience(Audience::peers([]))
        .expect("outside any peer group");
    step("the read ends with the offer", direct.closed()).await;
    assert!(
        direct.broadcast().is_closed(),
        "an ended read hands out a closed broadcast"
    );

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A direct read with `redial` dials the publisher again once its only session ends.
#[tokio::test]
#[traced_test]
async fn a_redialing_direct_read_survives_the_end_of_its_session() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let _cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");

    let direct = step(
        "bob reads alice directly",
        bob.node
            .subscribe(alice.path("cam"))
            .via(Via::Direct)
            .redial(),
    )
    .await
    .expect("the direct subscribe failed");
    let first = direct.session().expect("a session serves the read");
    read_counter(&direct.broadcast()).await;

    // Alice ends the only session, so no other session can take over.
    step("alice's session", session_with(&alice.node, bob.id()))
        .await
        .close(SessionError::Cancel.into());
    step("bob redials alice", async {
        while direct.session().is_none_or(|session| session == first) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    read_counter(&direct.broadcast()).await;
    // Past the two seconds a redialed session has to serve the path.
    stays_pending(
        "the read ended despite the redial",
        Duration::from_secs(3),
        direct.closed(),
    )
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A route-table read with `redial` dials the owner again once its only session ends.
#[tokio::test]
#[traced_test]
async fn a_redialing_route_table_read_survives_the_end_of_its_session() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let _cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");

    let read = step(
        "bob reads alice",
        bob.node.subscribe(alice.path("cam")).redial(),
    )
    .await
    .expect("the subscribe failed");
    let first = read.broadcast();
    read_counter(&first).await;

    step("alice's session", session_with(&alice.node, bob.id()))
        .await
        .close(SessionError::Cancel.into());
    step("bob redials alice", async {
        while read.broadcast().is_clone(&first) || read.broadcast().is_closed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    read_counter(&read.broadcast()).await;
    stays_pending(
        "the read ended despite the redial",
        Duration::from_secs(3),
        read.closed(),
    )
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A direct read with `redial` ends when the redialed session does not serve the path.
#[tokio::test]
#[traced_test]
async fn a_redialing_direct_read_ends_when_the_new_session_does_not_serve_the_path() {
    let alice = Peer::spawn().await;
    let bob = Peer::spawn().await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");

    let direct = step(
        "bob reads alice directly",
        bob.node
            .subscribe(alice.path("cam"))
            .via(Via::Direct)
            .redial(),
    )
    .await
    .expect("the direct subscribe failed");
    read_counter(&direct.broadcast()).await;

    // Alice stops publishing and ends the session at once, so the redial
    // reaches her but finds nothing at the path.
    let session = step("alice's session", session_with(&alice.node, bob.id())).await;
    drop(cam);
    session.close(SessionError::Cancel.into());
    step("the read ends after the redial", direct.closed()).await;
    eventually("bob redialed alice", || {
        bob.node
            .sessions()
            .get()
            .iter()
            .any(|session| session.peer() == alice.id())
    })
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
}

/// Returns a node that accepts `total` sessions at once, and `per_peer` of them from one peer.
async fn capped(total: usize, per_peer: usize) -> Peer {
    let config = NodeConfig::default()
        .with_max_sessions(total)
        .with_max_sessions_per_peer(per_peer);
    Peer::bare(config).await
}

/// Waits until `node` lists a session with `peer`.
async fn admitted(node: &Peer, peer: &Peer) {
    eventually("the node admits the session", || {
        sessions_with(node, peer) > 0
    })
    .await;
}

/// Dials `node` from `peer`'s endpoint outside its node, and returns why `node` closes the session.
async fn refused(peer: &Peer, node: &Peer) -> moq_net::Error {
    let transport = moq_transport_iroh::Transport::connect(&peer.endpoint, node.endpoint.addr())
        .await
        .expect("dial failed");
    // The handshake may finish before the refusal arrives.
    let client = moq_net::Client::new();
    match client
        .connect(moq_net::clock::Instant::now(), transport)
        .await
    {
        Ok((session, driver)) => {
            let raw = RawSession::driven(session, driver);
            step("the node closes the session", raw.session.closed()).await
        }
        Err(err) => err,
    }
}

fn too_many(err: &moq_net::Error) -> bool {
    matches!(err, moq_net::Error::Session(SessionError::TooManyRequests))
}

/// A peer past its cap of accepted sessions is refused, and another peer is not.
#[tokio::test]
#[traced_test]
async fn a_peer_past_its_session_cap_is_refused() {
    let bob = capped(8, 1).await;
    let alice = Peer::spawn().await;
    let carol = Peer::spawn().await;
    let _session = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    admitted(&bob, &alice).await;

    let err = refused(&alice, &bob).await;
    assert!(too_many(&err), "{err:?}");
    let _other = step("carol's dial", carol.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    admitted(&bob, &carol).await;

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

/// A node at its cap of accepted sessions refuses a new peer.
#[tokio::test]
#[traced_test]
async fn the_session_cap_refuses_a_new_peer() {
    let bob = capped(1, 8).await;
    let alice = Peer::spawn().await;
    let carol = Peer::spawn().await;
    let _session = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    admitted(&bob, &alice).await;

    let err = refused(&carol, &bob).await;
    assert!(too_many(&err), "{err:?}");

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

/// A session that closed frees its slot for another peer, which a refusal took nothing from.
#[tokio::test]
#[traced_test]
async fn a_closed_session_frees_its_slot() {
    let bob = capped(1, 8).await;
    let alice = Peer::spawn().await;
    let carol = Peer::spawn().await;
    let session = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    admitted(&bob, &alice).await;
    assert!(too_many(&refused(&carol, &bob).await));

    session.close(SessionError::Cancel.into());
    eventually("bob drops the session", || sessions_with(&bob, &alice) == 0).await;
    let _other = step("carol's dial", carol.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    admitted(&bob, &carol).await;

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
}

/// A peer at its cap of one session reconnects at once after closing it.
#[tokio::test]
#[traced_test]
async fn a_peer_at_its_session_cap_reconnects() {
    let bob = capped(8, 1).await;
    let alice = Peer::spawn().await;
    let mut accepted = bob.node.accepted();
    let first = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    let old = step("bob accepts", accepted.next())
        .await
        .expect("node gone");

    first.close(SessionError::Cancel.into());
    let _second = step("dial again", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial again");
    let new = step("bob accepts the reconnect", accepted.next())
        .await
        .expect("node gone");
    assert_eq!(new.peer(), alice.id());
    assert_ne!(new, old);

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A peer the policy rejects takes no slot from a peer it admits.
#[tokio::test]
#[traced_test]
async fn a_rejected_peer_holds_no_slot() {
    let alice = Peer::spawn().await;
    let mallory = Peer::spawn().await;
    let allowed = alice.id();
    let policy =
        policy::Open(Grant::subscribe_only()).filter(move |request| *request.peer() == allowed);
    let bob = Peer::bare(
        NodeConfig::default()
            .with_policy(policy)
            .with_max_sessions(1),
    )
    .await;
    let err = refused(&mallory, &bob).await;
    assert!(
        matches!(err, moq_net::Error::Session(SessionError::Unauthorized)),
        "{err:?}"
    );

    let _session = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    admitted(&bob, &alice).await;

    alice.shutdown().await;
    bob.shutdown().await;
    mallory.shutdown().await;
}

/// Peers that stall their handshake never keep a peer the policy admits from connecting.
///
/// Nine keys open eight connections each and never send SETUP: more than the
/// 64 places for sessions that wait for admission, so the oldest are closed.
#[tokio::test]
#[traced_test]
async fn stalled_handshakes_do_not_keep_an_admitted_peer_out() {
    let bob = capped(1, 8).await;
    let alice = Peer::spawn().await;
    let (mut keys, mut stalls) = (Vec::new(), Vec::new());
    for _ in 0..9 {
        let mallory = test_util::endpoint().await;
        keys.push(mallory.clone());
        for _ in 0..8 {
            let stall = mallory.connect(bob.endpoint.addr(), iroh_live_node::ALPN);
            stalls.push(step("a stalled dial", stall).await.expect("connects"));
        }
    }
    eventually("bob closes the oldest stalls", || {
        stalls
            .iter()
            .filter(|stall| stall.close_reason().is_some())
            .count()
            >= 8
    })
    .await;

    let _session = step("dial", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("failed to dial");
    admitted(&bob, &alice).await;

    alice.shutdown().await;
    bob.shutdown().await;
}

/// Stalled handshakes never close the place of a peer whose session the policy decides.
///
/// A queue holds alice's request while nine keys open eight connections each
/// and never send SETUP, more than the 64 places for sessions that wait for
/// admission. The stalls close each other, and the queue's answer admits
/// alice.
#[tokio::test]
#[traced_test]
async fn stalled_handshakes_do_not_close_a_peer_under_decision() {
    let queue = policy::Queue::new(16);
    let config = NodeConfig::default()
        .with_policy(queue.clone())
        .with_decide_timeout(TIMEOUT);
    let bob = Peer::bare(config).await;
    let alice = Peer::spawn().await;
    let dialing = {
        let (node, addr) = (alice.node.clone(), bob.endpoint.addr());
        tokio::spawn(async move { node.connect(addr).await })
    };
    let request = step("alice's request", queue.next())
        .await
        .expect("an open queue");
    let (mut keys, mut stalls) = (Vec::new(), Vec::new());
    for _ in 0..9 {
        let mallory = test_util::endpoint().await;
        keys.push(mallory.clone());
        for _ in 0..8 {
            let stall = mallory.connect(bob.endpoint.addr(), iroh_live_node::ALPN);
            stalls.push(step("a stalled dial", stall).await.expect("connects"));
        }
    }
    eventually("bob closes the oldest stalls", || {
        stalls
            .iter()
            .filter(|stall| stall.close_reason().is_some())
            .count()
            >= 8
    })
    .await;

    request.admit(Grant::subscribe_only());
    step("alice's dial", dialing)
        .await
        .expect("the dial task panicked")
        .expect("alice dials bob");
    admitted(&bob, &alice).await;

    alice.shutdown().await;
    bob.shutdown().await;
}
