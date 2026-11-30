//! Setting up and shutting down a node with rooms through `RoomsNode`.

#![cfg(feature = "rooms")]

use iroh_live::{
    RoomsNode,
    rooms::{Room, RoomTicket},
};
use iroh_live_node::test_util::{endpoint, step};
use n0_tracing_test::traced_test;
use n0_watcher::Watcher as _;

/// Waits until `room` lists member `peer`, or no longer does.
async fn until_member(room: &Room, peer: iroh::EndpointId, listed: bool) {
    let mut state = room.state();
    step("the room state", async {
        while state.get().members.contains_key(&peer) != listed {
            state.updated().await.expect("room gone");
        }
    })
    .await;
}

/// A shut down rooms node leaves its room at once and closes its endpoint, also after its peer went away.
#[tokio::test]
#[traced_test]
async fn a_shut_down_rooms_node_leaves_its_rooms() {
    let alice = RoomsNode::new(endpoint().await);
    let bob = RoomsNode::new(endpoint().await);
    let room_a = alice
        .rooms
        .join(&RoomTicket::generate(), Some("alice".into()))
        .await
        .expect("join");
    let room_b = bob
        .rooms
        .join(&room_a.ticket(), Some("bob".into()))
        .await
        .expect("join");
    until_member(&room_a, bob.node.id(), true).await;

    // Bob's room handle stays alive, so only the leave can tell Alice. Without
    // it she would list Bob until his lease runs out, minutes later.
    step("bob shuts down", bob.shutdown()).await;
    until_member(&room_a, bob.node.id(), false).await;
    assert!(bob.node.endpoint().is_closed(), "the endpoint stays open");
    drop(room_b);

    step("alice shuts down", alice.shutdown()).await;
    assert!(alice.node.endpoint().is_closed(), "the endpoint stays open");
}
