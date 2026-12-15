//! Shared harness for the rooms tests.

#![allow(dead_code, reason = "each test file only uses a subset of the harness")]

pub(crate) use iroh_live_node::test_util::TIMEOUT;
use iroh_live_node::{
    NodeConfig,
    test_util::{TestNode, step},
};
use iroh_live_rooms::{JoinOptions, Room, RoomService, RoomState, RoomTicket};
use n0_watcher::Watcher;

/// A [`TestNode`] with rooms, whose router accepts both.
#[derive(Debug, derive_more::Deref)]
pub(crate) struct Peer {
    #[deref]
    test: TestNode,
    pub(crate) rooms: RoomService,
}

impl Peer {
    /// Spawns a peer that lets other peers publish into it only at their own live paths.
    ///
    /// Room paths need no grant: each room's peer group lets its members
    /// publish at their own room paths.
    pub(crate) async fn spawn() -> Self {
        Self::spawn_with(NodeConfig::default()).await
    }

    /// Spawns a peer with `config`, which declares the rooms peer area beside `live/{peer}`.
    async fn spawn_with(config: NodeConfig) -> Self {
        let config = config
            .with_peer_area(RoomService::peer_area())
            .expect("apart from live");
        let mut rooms = None;
        let test = TestNode::spawn_with(config, |node, router| {
            rooms
                .insert(RoomService::new(node).expect("the rooms area"))
                .mount(router)
        })
        .await;
        Self {
            test,
            rooms: rooms.expect("mounted"),
        }
    }

    /// Joins the room `ticket` names under `name`.
    pub(crate) async fn join(&self, ticket: &RoomTicket, name: &str) -> Room {
        step(
            "timed out joining",
            self.rooms.join(ticket, Some(name.to_owned())),
        )
        .await
        .expect("failed to join the room")
    }

    /// Joins the room `ticket` names under `name`, with `options`.
    pub(crate) async fn join_with(
        &self,
        ticket: &RoomTicket,
        name: &str,
        options: JoinOptions,
    ) -> Room {
        step(
            "timed out joining",
            self.rooms.join_with(ticket, Some(name.to_owned()), options),
        )
        .await
        .expect("failed to join the room")
    }
}

/// Creates two peers in one fresh room, the second bootstrapping from the first.
pub(crate) async fn two_peers_in_room() -> (Peer, Room, Peer, Room) {
    let peer_a = Peer::spawn().await;
    let room_a = peer_a.join(&RoomTicket::generate(), "alice").await;
    let peer_b = Peer::spawn().await;
    let room_b = peer_b.join(&room_a.ticket(), "bob").await;
    (peer_a, room_a, peer_b, room_b)
}

/// Waits until `room`'s state satisfies `predicate`, and returns that state.
pub(crate) async fn wait_for_state(
    room: &Room,
    what: &str,
    mut predicate: impl FnMut(&RoomState) -> bool,
) -> RoomState {
    let mut state = room.state();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let current = state.get();
            if predicate(&current) {
                return current;
            }
            state.updated().await.expect("room gone");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for: {what}"))
}
