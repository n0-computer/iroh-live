//! Session lifecycle over real QUIC connections between two iroh endpoints.

mod common;

use std::time::Duration;

use common::{Peer, TIMEOUT, announced, origin, publish, read_counter, stays_pending, step};
use iroh_live_node::{Audience, Direction, Error, Reach};
use moq_net::SessionError;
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
            bob.node
                .subscribe(alice.path("cam"), Reach::Direct(alice.id())),
        )
        .await
        .expect("bob's subscribe failed");
        read_counter(&from_alice.broadcast()).await;
        let from_bob = step(
            "alice subscribes to bob",
            alice
                .node
                .subscribe(bob.path("cam"), Reach::Direct(bob.id())),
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
        bob.node
            .subscribe(alice_cam.path(), Reach::Direct(alice.id())),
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
