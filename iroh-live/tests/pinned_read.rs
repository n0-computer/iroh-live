//! Media read under a peer group's root closes with the read.

#![cfg(feature = "player")]

use iroh_live::{Grant, NodeConfig, Publication, media::SubscriptionExt, policy::Open};
use iroh_live_node::test_util::{TestNode, step, with_groups};
use n0_tracing_test::traced_test;

/// A member's media closes when it withdraws its broadcast, since only its sessions serve the read.
#[tokio::test]
#[traced_test]
async fn a_members_media_closes_with_the_read() {
    let spawn = || {
        let policy = Open(Grant::subscribe_only());
        TestNode::spawn(with_groups(NodeConfig::default().with_policy(policy)))
    };
    let (alice, bob) = (spawn().await, spawn().await);
    let groups = [&alice, &bob].map(|node| {
        let group = node.node.peer_group("groups/party").expect("a peer group");
        group.set_members([alice.id(), bob.id()]);
        group
    });
    let cam: Publication = groups[1].publish("cam").build().expect("publish");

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
