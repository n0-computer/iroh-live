//! Watching a room member's broadcast across subscriptions with `RoomExt::remote_broadcast`.

#![cfg(all(feature = "rooms", feature = "player", feature = "publisher"))]

use std::time::Duration;

use iroh_live::{
    Publication,
    media::{
        LocalBroadcast, PlayerConfig, RoomExt, VideoEncoding, VideoFrames, VideoRendition,
        VideoSource, video,
    },
    rooms::{Room, RoomService, RoomTicket},
};
use iroh_live_node::{
    NodeConfig, PeerAreas,
    test_util::{TIMEOUT, TestNode, step},
};
use moq_net::SessionError;
use n0_tracing_test::traced_test;
use n0_watcher::Watcher as _;

/// Spawns a node with rooms on the default config and the rooms peer area, which is all rooms need.
async fn spawn() -> (TestNode, RoomService) {
    let areas = PeerAreas::default()
        .with_area(RoomService::peer_area())
        .expect("apart from live");
    let config = NodeConfig::default()
        .with_peer_areas(areas)
        .expect("declares live");
    let mut rooms = None;
    let test = TestNode::spawn_with(config, |node, router| {
        rooms
            .insert(RoomService::new(node).expect("the rooms area"))
            .mount(router)
    })
    .await;
    (test, rooms.expect("mounted"))
}

/// Waits until `room` lists `name` of member `peer`, or no longer does.
async fn until_listed(room: &Room, peer: iroh::EndpointId, name: &str, listed: bool) {
    let mut state = room.state();
    step("the room state", async {
        loop {
            let lists = state
                .get()
                .members
                .get(&peer)
                .is_some_and(|member| member.broadcasts.contains(name));
            if lists == listed {
                return;
            }
            state.updated().await.expect("room gone");
        }
    })
    .await;
}

/// Waits for `count` pictures from `frames`.
async fn pictures(frames: &mut VideoFrames, count: usize, what: &str) {
    step(what, async {
        for _ in 0..count {
            frames.next().await.expect("the frames ended");
        }
    })
    .await;
}

/// A watched broadcast waits for the member, plays through a failed session, and closes once unlisted.
#[tokio::test]
#[traced_test]
async fn a_watched_broadcast_follows_the_member() {
    let (peer_a, rooms_a) = spawn().await;
    let room_a = step("a joins", rooms_a.join(&RoomTicket::generate(), None))
        .await
        .expect("join");
    let (peer_b, rooms_b) = spawn().await;
    let room_b = step("b joins", rooms_b.join(&room_a.ticket(), None))
        .await
        .expect("join");
    let a = peer_a.id();

    // Watched before the member publishes, so the first subscription waits.
    let watched = room_b.remote_broadcast(a, "cam");
    let player = watched.play(PlayerConfig::default()).expect("play");
    let mut frames = player.video_frames();

    let cam: Publication<LocalBroadcast> = room_a
        .publish("cam")
        .expect("joined")
        .build()
        .expect("publish");
    let rate = video::FrameRate::new(30, 1).expect("a valid rate");
    let size = video::Size::new(640, 360);
    cam.broadcast()
        .set_video(
            VideoSource::test_pattern(size, rate).expect("test pattern"),
            VideoEncoding::single(VideoRendition::p360()),
        )
        .expect("set video");
    pictures(&mut frames, 3, "the first pictures").await;

    // A failed session ends the subscription while a still lists the name.
    let probe = step("b subscribes", room_b.subscribe(a, "cam"))
        .await
        .expect("subscribe");
    let session = probe.session().expect("a direct session");
    session.close(SessionError::Cancel.into());
    step("the subscription ends", probe.closed()).await;
    // Skip what arrived before the close.
    tokio::time::sleep(Duration::from_millis(500)).await;
    pictures(&mut frames, 1, "a picture around the close").await;
    pictures(&mut frames, 5, "pictures after the session failed").await;
    assert!(!watched.is_closed(), "the member still lists the broadcast");
    // Once a stops listing the name, the watched broadcast closes.
    drop(cam);
    until_listed(&room_b, a, "cam", false).await;
    tokio::time::timeout(TIMEOUT, watched.closed())
        .await
        .expect("the watched broadcast closed");

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}
