//! A pinned read's media closes with the read.

#![cfg(feature = "player")]

use iroh_live::{Publication, media::SubscriptionExt};
use iroh_live_node::test_util::{TestNode, step};
use n0_tracing_test::traced_test;

/// A member's media closes when the member withdraws its broadcast, since the read is pinned to the member's sessions.
#[tokio::test]
#[traced_test]
async fn a_members_media_closes_with_the_read() {
    let (alice, bob) = (TestNode::open().await, TestNode::open().await);
    let groups = [&alice, &bob].map(|node| {
        let group = node.node.peer_group("party").expect("a peer group");
        group.set_members([alice.id(), bob.id()]);
        group
    });
    let cam: Publication = bob
        .node
        .publish("cam")
        .to_peer_group(&groups[1])
        .build()
        .expect("publish");

    let read = step(
        "alice reads bob's broadcast",
        alice.node.subscribe(cam.path()),
    )
    .await
    .expect("subscribe");
    let remote = read.remote_broadcast();
    drop(cam);
    step("the media closes with the read", remote.closed()).await;
    for node in [alice, bob] {
        node.shutdown().await;
    }
}
