//! Rooms over real QUIC connections.
//!
//! Broadcasts carry a plain data track, since rooms know nothing of media.

mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use common::{Peer, TIMEOUT, two_peers_in_room, wait_for_state};
use iroh::EndpointId;
use iroh_live_node::{Publication, test_util::step};
use iroh_live_rooms::{Error, MemberConnection, Room, RoomState, RoomTicket, chat::Chat};
use moq_net::{SessionError, Timestamp, announce, broadcast, track};
use n0_future::task::AbortOnDropHandle;
use n0_tracing_test::traced_test;
use n0_watcher::Watcher as _;

/// The name of the data track.
const DATA_TRACK: &str = "data";

/// A read still waiting for a member's broadcast fails with `Left` once the room is left.
#[tokio::test]
async fn leaving_ends_a_pending_read() {
    let (a, room_a, b, room_b) = two_peers_in_room().await;
    wait_for_state(&room_b, "a listed", |s| s.members.contains_key(&a.id())).await;
    let read = room_b.subscribe(a.id(), "not-published");
    tokio::pin!(read);
    tokio::select! {
        result = &mut read => panic!("early result {result:?}"),
        () = step("connected", async {
            while b.node.sessions().get().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }) => {}
    }
    room_b.leave().await;
    let result = tokio::time::timeout(Duration::from_secs(2), &mut read).await;
    assert!(
        matches!(result, Ok(Err(Error::Left { .. }))),
        "pending read after leave: {result:?}"
    );
    drop(room_a);
}

/// Publishes a broadcast into `room` as `name`, whose data track writes a counter.
fn publish_counter(
    room: &Room,
    name: &str,
) -> Result<(Publication, AbortOnDropHandle<()>), iroh_live_rooms::Error> {
    let publication: Publication = room.publish(name)?.build()?;
    let writer = counting_into(publication.broadcast());
    Ok((publication, writer))
}

/// Returns a predicate that holds once a room state lists `member` with a `cam` broadcast.
fn lists_cam(member: EndpointId) -> impl Fn(&RoomState) -> bool + Copy {
    lists(member, "cam")
}

/// Returns a predicate that holds once a room state lists `member` with the broadcast `name`.
fn lists(member: EndpointId, name: &'static str) -> impl Fn(&RoomState) -> bool + Copy {
    move |state| {
        state
            .members
            .get(&member)
            .is_some_and(|peer| peer.broadcasts.contains(name))
    }
}

/// Writes a counter into `broadcast`'s data track every 20 ms.
fn counting_into(broadcast: &broadcast::Producer) -> AbortOnDropHandle<()> {
    let mut track = broadcast
        .create_track(
            DATA_TRACK,
            track::Info::default().with_timescale(moq_net::Timescale::MILLI),
        )
        .expect("data track");
    let writer = tokio::spawn(async move {
        for counter in 0u32.. {
            if track
                .write_frame(moq_net::frame::Frame::new(
                    Timestamp::from(moq_net::clock::Instant::now()),
                    counter.to_be_bytes().to_vec(),
                ))
                .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    AbortOnDropHandle::new(writer)
}

/// Two members see each other, their display names, and what each publishes.
#[tokio::test]
#[traced_test]
async fn members_see_each_other_and_their_broadcasts() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let _cam_a = publish_counter(&room_a, "cam").expect("publish");
    let _cam_b = publish_counter(&room_b, "cam").expect("publish");

    let (a, b) = (peer_a.id(), peer_b.id());
    let seen_by_b = wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;
    assert_eq!(seen_by_b.members[&a].display_name.as_deref(), Some("alice"));
    assert!(
        !seen_by_b.members.contains_key(&b),
        "a room does not list its own member"
    );
    wait_for_state(&room_a, "a sees b's cam", lists_cam(b)).await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A member subscribes to another's broadcast on demand and reads it.
#[tokio::test]
#[traced_test]
async fn a_member_subscribes_on_demand() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let _cam = publish_counter(&room_a, "cam").expect("publish");
    let a = peer_a.id();
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;

    let subscription = tokio::time::timeout(TIMEOUT, room_b.subscribe(a, "cam"))
        .await
        .expect("timed out subscribing")
        .expect("subscribe");
    let mut track = subscription
        .broadcast()
        .track(DATA_TRACK)
        .expect("data track")
        .subscribe(None)
        .await
        .expect("subscribe to the track")
        .ordered();
    let mut previous = None;
    for index in 0..5 {
        let mut group = tokio::time::timeout(TIMEOUT, track.next_group())
            .await
            .unwrap_or_else(|_| panic!("timed out on frame {index}"))
            .expect("track failed")
            .expect("track ended");
        let frame = group.read_frame().await.expect("group").expect("a frame");
        let value = u32::from_be_bytes(frame.payload[..].try_into().expect("4 bytes"));
        if let Some(previous) = previous {
            assert_eq!(value, previous + 1, "frame {index}: a contiguous counter");
        }
        previous = Some(value);
    }

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Ending a broadcast leaves the member in the room.
#[tokio::test]
#[traced_test]
async fn ending_a_broadcast_keeps_the_member() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let (cam, writer) = publish_counter(&room_a, "cam").expect("publish");
    let a = peer_a.id();
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;

    drop(writer);
    cam.broadcast().close();
    let state = wait_for_state(&room_b, "a's cam is gone", |state| {
        state
            .members
            .get(&a)
            .is_some_and(|peer| peer.broadcasts.is_empty())
    })
    .await;
    assert!(state.members.contains_key(&a), "a is still a member");

    // And the name is free to publish again, and comes back for the others.
    let _again = publish_counter(&room_a, "cam").expect("publish again");
    wait_for_state(&room_b, "a's cam is back", lists_cam(a)).await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A member that leaves is gone at once for the others, and its handles stop working.
#[tokio::test]
#[traced_test]
async fn leaving_is_seen_at_once() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    wait_for_state(&room_b, "b sees a", |state| state.members.contains_key(&a)).await;

    room_a.leave().await;
    wait_for_state(&room_b, "a is gone", |state| {
        !state.members.contains_key(&a)
    })
    .await;

    let err = room_a
        .subscribe(peer_b.id(), "cam")
        .await
        .expect_err("subscribe after leaving");
    assert!(matches!(err, Error::Left { .. }), "{err:#}");
    let Err(err) = publish_counter(&room_a, "cam") else {
        panic!("publish after leaving")
    };
    assert!(matches!(err, Error::Left { .. }), "{err:#}");
    assert!(Chat::new(&room_a).is_err(), "a chat after leaving");
    // Idempotent.
    room_a.leave().await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Returns a predicate that holds once a room state lists `member` as `connected`, or not.
///
/// Not connected means [`MemberConnection::Disconnected`]: unknown matches neither.
fn connected(member: EndpointId, connected: bool) -> impl Fn(&RoomState) -> bool + Copy {
    move |state| {
        state
            .members
            .get(&member)
            .is_some_and(|peer| match peer.connection {
                MemberConnection::Connected => connected,
                MemberConnection::Disconnected { .. } => !connected,
                MemberConnection::Unknown => false,
            })
    }
}

/// How soon a member whose sessions close must be seen as disconnected.
const DISCONNECT_NOTICE: Duration = Duration::from_secs(5);

/// A member that goes away without leaving is marked disconnected, and stays listed.
#[tokio::test]
#[traced_test]
async fn a_member_that_vanishes_is_marked_disconnected() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let _cam = publish_counter(&room_a, "cam").expect("publish");
    let a = peer_a.id();
    let state = wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;
    assert_eq!(
        state.members[&a].connection,
        MemberConnection::Unknown,
        "b has no session with a yet"
    );

    let _subscription = tokio::time::timeout(TIMEOUT, room_b.subscribe(a, "cam"))
        .await
        .expect("timed out subscribing")
        .expect("subscribe");
    wait_for_state(&room_b, "b sees a connected", connected(a, true)).await;

    // The process ends without leaving the room: its endpoint closes under
    // it. A shutdown would leave the room first, which removes the member.
    peer_a.endpoint.close().await;
    drop(room_a);
    drop(peer_a);
    let state = tokio::time::timeout(
        DISCONNECT_NOTICE,
        wait_for_state(&room_b, "b sees a disconnected", connected(a, false)),
    )
    .await
    .expect("a was not marked disconnected in time");
    assert!(
        lists_cam(a)(&state),
        "a is still listed with its cam: {state:?}"
    );

    peer_b.shutdown().await;
}

/// A member whose session closes is disconnected, and connected again on a new session.
#[tokio::test]
#[traced_test]
async fn a_member_that_reconnects_is_connected_again() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let _cam = publish_counter(&room_a, "cam").expect("publish");
    let (a, b) = (peer_a.id(), peer_b.id());
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;
    wait_for_state(&room_a, "a sees b", |state| state.members.contains_key(&b)).await;

    let subscription = tokio::time::timeout(TIMEOUT, room_b.subscribe(a, "cam"))
        .await
        .expect("timed out subscribing")
        .expect("subscribe");
    wait_for_state(&room_b, "b sees a connected", connected(a, true)).await;
    wait_for_state(&room_a, "a sees b connected", connected(b, true)).await;

    drop(subscription);
    let session = peer_b.node.connect(a).await.expect("the open session");
    session.close(SessionError::Cancel.into());
    for (room, peer, what) in [(&room_b, a, "b sees a"), (&room_a, b, "a sees b")] {
        tokio::time::timeout(
            DISCONNECT_NOTICE,
            wait_for_state(room, what, connected(peer, false)),
        )
        .await
        .unwrap_or_else(|_| panic!("timed out: {what} disconnected"));
    }

    let _subscription = tokio::time::timeout(TIMEOUT, room_b.subscribe(a, "cam"))
        .await
        .expect("timed out subscribing again")
        .expect("subscribe again");
    wait_for_state(&room_b, "b sees a connected again", connected(a, true)).await;
    wait_for_state(&room_a, "a sees b connected again", connected(b, true)).await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A connected member that leaves is removed at once, not merely disconnected.
#[tokio::test]
#[traced_test]
async fn a_connected_member_that_leaves_is_removed() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let _cam = publish_counter(&room_a, "cam").expect("publish");
    let a = peer_a.id();
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;
    let _subscription = tokio::time::timeout(TIMEOUT, room_b.subscribe(a, "cam"))
        .await
        .expect("timed out subscribing")
        .expect("subscribe");
    wait_for_state(&room_b, "b sees a connected", connected(a, true)).await;

    room_a.leave().await;
    wait_for_state(&room_b, "a is gone", |state| {
        !state.members.contains_key(&a)
    })
    .await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A room broadcast reaches members only, while a public one reaches anyone.
#[tokio::test]
#[traced_test]
async fn room_broadcasts_are_private() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let _cam = publish_counter(&room_a, "cam").expect("publish");
    let a = peer_a.id();
    let private_path = room_a.path_for(a, "cam").expect("a path");
    // At a's own live path, outside the room.
    let public: Publication = peer_a.node.publish("public").build().expect("publish");
    let _public_writer = counting_into(public.broadcast());
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;
    room_b
        .subscribe(a, "cam")
        .await
        .expect("a member subscribes");

    // The outsider lets every peer publish under the room's root, so only
    // the audience of a's room broadcast keeps it out.
    let outsider = Peer::spawn_granting(&[room_a.ticket().room_id().root().as_str()]).await;
    tokio::time::timeout(TIMEOUT, outsider.node.subscribe(public.path()).from(a))
        .await
        .expect("timed out")
        .expect("the public broadcast is there for anyone");
    assert!(
        refused(&outsider, private_path.as_str(), a).await,
        "a peer outside the room resolved a room broadcast"
    );

    outsider.shutdown().await;
    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Returns whether `peer` still cannot read `publisher`'s `path` after three seconds.
///
/// Only a timeout counts. A publisher hides a path by not announcing it, so
/// an error would come from `peer`'s own node instead.
async fn refused(peer: &Peer, path: &str, publisher: EndpointId) -> bool {
    let subscribe = peer.node.subscribe(path).from(publisher);
    tokio::time::timeout(Duration::from_secs(3), subscribe)
        .await
        .is_err()
}

/// A member in two rooms shows each room's broadcast to that room's members only.
///
/// Bob and Carol each let every peer publish under the root of the room they
/// are not in. So their own nodes accept both of Alice's paths, and only the
/// audience of each of Alice's publications keeps the other room's member out.
#[tokio::test]
#[traced_test]
async fn a_member_in_two_rooms_is_visible_per_room() {
    let (ticket_x, ticket_y) = (RoomTicket::generate(), RoomTicket::generate());
    let peer_a = Peer::spawn().await;
    let room_x = peer_a.join(&ticket_x, "alice").await;
    let peer_b = Peer::spawn_granting(&[ticket_y.room_id().root().as_str()]).await;
    let room_bx = peer_b.join(&room_x.ticket(), "bob").await;
    let room_y = peer_a.join(&ticket_y, "alice").await;
    let peer_c = Peer::spawn_granting(&[ticket_x.room_id().root().as_str()]).await;
    let room_cy = peer_c.join(&room_y.ticket(), "carol").await;
    let _cam_x = publish_counter(&room_x, "cam").expect("publish");
    let _cam_y = publish_counter(&room_y, "cam").expect("publish");
    let a = peer_a.id();
    let path_x = room_x.path_for(a, "cam").expect("a path");
    let path_y = room_y.path_for(a, "cam").expect("a path");

    wait_for_state(&room_bx, "bob sees a's cam", lists_cam(a)).await;
    wait_for_state(&room_cy, "carol sees a's cam", lists_cam(a)).await;
    room_bx.subscribe(a, "cam").await.expect("bob reads room x");
    room_cy
        .subscribe(a, "cam")
        .await
        .expect("carol reads room y");

    let (bob_refused, carol_refused) = tokio::join!(
        refused(&peer_b, path_y.as_str(), a),
        refused(&peer_c, path_x.as_str(), a)
    );
    assert!(bob_refused, "bob resolved alice's broadcast in room y");
    assert!(carol_refused, "carol resolved alice's broadcast in room x");

    peer_c.shutdown().await;
    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A broadcast name must be one path segment.
#[tokio::test]
#[traced_test]
async fn invalid_names_are_refused() {
    let peer = Peer::spawn().await;
    let room = peer.join(&RoomTicket::generate(), "solo").await;
    for name in ["", "someone/cam"] {
        let Err(err) = publish_counter(&room, name) else {
            panic!("an invalid name")
        };
        assert!(
            matches!(
                err,
                Error::Node(iroh_live_node::Error::InvalidName { .. }, ..)
            ),
            "{err:#}"
        );
    }
    peer.shutdown().await;
}

/// A member renaming itself is seen by the others.
#[tokio::test]
#[traced_test]
async fn a_new_display_name_is_seen() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    room_a.set_display_name(Some("ada".into()));
    wait_for_state(&room_b, "b sees a's new name", |state| {
        state
            .members
            .get(&a)
            .is_some_and(|peer| peer.display_name.as_deref() == Some("ada"))
    })
    .await;
    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Leaving through one handle leaves for every clone of it.
#[tokio::test]
#[traced_test]
async fn leaving_through_one_handle_leaves_for_all() {
    let (peer_a, room_a, peer_b, _room_b) = two_peers_in_room().await;
    let other = room_a.clone();
    room_a.leave().await;
    let Err(err) = publish_counter(&other, "cam") else {
        panic!("publish after leaving")
    };
    assert!(matches!(err, Error::Left { .. }), "{err:#}");
    let err = other
        .subscribe(peer_b.id(), "cam")
        .await
        .expect_err("subscribe after leaving");
    assert!(matches!(err, Error::Left { .. }), "{err:#}");
    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A room publication lives at `rooms/<room id>/<member>/<name>`, and the other members list it.
#[tokio::test]
#[traced_test]
async fn a_room_publication_lands_at_the_room_path() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    let (cam, _writer) = publish_counter(&room_a, "cam").expect("publish");
    assert_eq!(
        cam.path().as_str(),
        format!("rooms/{}/{a}/cam", room_a.ticket().room_id())
    );
    assert_eq!(cam.path(), &room_a.path_for(a, "cam").expect("a path"));
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;
    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Dropping a room publication takes the name out of the member's announcement, and frees it.
#[tokio::test]
#[traced_test]
async fn dropping_a_publication_takes_the_name_out_of_the_room() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    let cam = publish_counter(&room_a, "cam").expect("publish");
    let listed = lists_cam(a);
    wait_for_state(&room_b, "b sees a's cam", listed).await;

    drop(cam);
    wait_for_state(&room_b, "a's cam is gone", |state| !listed(state)).await;

    let _again = publish_counter(&room_a, "cam").expect("publish again");
    wait_for_state(&room_b, "a's cam is back", listed).await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A member that leaves loses the paths the room offered it.
#[tokio::test]
#[traced_test]
async fn a_member_that_leaves_loses_the_paths() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let (a, b) = (peer_a.id(), peer_b.id());
    let _cam = publish_counter(&room_a, "cam").expect("publish");
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;
    let subscription = tokio::time::timeout(TIMEOUT, room_b.subscribe(a, "cam"))
        .await
        .expect("timed out subscribing")
        .expect("subscribe");
    let path = subscription.path().to_owned();
    let mut updates = peer_b.node.route_table().announced();
    until_announced(&mut updates, path.as_str(), true).await;

    room_b.leave().await;
    wait_for_state(&room_a, "b is gone", |state| {
        !state.members.contains_key(&b)
    })
    .await;
    until_announced(&mut updates, path.as_str(), false).await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Waits until `updates` lists `path` as present, or as absent.
async fn until_announced(updates: &mut announce::Consumer, path: &str, present: bool) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let update = updates.next().await.expect("origin closed");
            let (announce, is_present) = match &update {
                announce::Event::Present(announce) => (announce, true),
                announce::Event::Absent(announce) => (announce, false),
                other => panic!("an announce event this test does not know: {other:?}"),
            };
            if announce.prefix.as_str() == path && is_present == present {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {path} present: {present}"));
}

/// A rejoined room publishes a name again once the old publication dropped.
#[tokio::test]
#[traced_test]
async fn a_rejoined_room_publishes_a_dropped_name_again() {
    let peer = Peer::spawn().await;
    let ticket = RoomTicket::generate();
    let room = peer.join(&ticket, "alice").await;
    let path = format!("rooms/{}/{}/cam", ticket.room_id(), peer.id());
    let mut updates = peer.node.route_table().announced();
    let cam = publish_counter(&room, "cam").expect("publish");
    until_announced(&mut updates, &path, true).await;

    drop((room, cam));
    until_announced(&mut updates, &path, false).await;
    let room = peer.join(&ticket, "alice").await;
    let _again = publish_counter(&room, "cam").expect("publish after rejoining");

    peer.shutdown().await;
}

/// A broadcast held across a leave reaches the members of the room joined again.
#[tokio::test]
#[traced_test]
async fn a_publication_held_across_a_rejoin_reaches_the_members() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let (a, b) = (peer_a.id(), peer_b.id());
    let ticket = room_a.ticket();
    let (_cam, _writer) = publish_counter(&room_a, "cam").expect("publish");
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;

    room_a.leave().await;
    drop(room_a);
    wait_for_state(&room_b, "a is gone", |state| {
        !state.members.contains_key(&a)
    })
    .await;
    let room_a = peer_a.join(&ticket, "alice").await;
    wait_for_state(&room_a, "a sees b", |state| state.members.contains_key(&b)).await;
    wait_for_state(&room_b, "b lists a's cam again", lists_cam(a)).await;
    step("b reads a's cam", room_b.subscribe(a, "cam"))
        .await
        .expect("the held publication follows the new membership");

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A rejoin while a handle of the left room lives reuses the room's peer group.
///
/// The node allows one peer group per root, and the left handle keeps the old
/// one alive, so a join that created a new peer group would fail.
#[tokio::test]
#[traced_test]
async fn a_rejoin_while_a_left_handle_lives_succeeds() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let (a, b) = (peer_a.id(), peer_b.id());
    room_a.leave().await;
    let again = peer_a.join(&room_a.ticket(), "alice").await;
    wait_for_state(&again, "a sees b", |state| state.members.contains_key(&b)).await;
    let _cam = publish_counter(&again, "cam").expect("publish");
    wait_for_state(&room_b, "b sees a's cam", lists_cam(a)).await;
    step("b reads a's cam", room_b.subscribe(a, "cam"))
        .await
        .expect("the rejoined room's broadcast reaches b");
    let Err(err) = publish_counter(&room_a, "cam") else {
        panic!("publish through the left handle")
    };
    assert!(matches!(err, Error::Left { .. }), "{err:#}");

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Leaving a room joined twice here leaves it for both handles, which share one room.
#[tokio::test]
#[traced_test]
async fn leaving_a_room_joined_twice_leaves_both_handles() {
    let peer = Peer::spawn().await;
    let ticket = RoomTicket::generate();
    let room = peer.join(&ticket, "alice").await;
    let again = peer.join(&ticket, "ada").await;
    again.leave().await;
    let Err(err) = publish_counter(&room, "cam") else {
        panic!("one room, left through the second handle")
    };
    assert!(matches!(err, Error::Left { .. }), "{err:#}");
    peer.shutdown().await;
}

/// A join right after [`Room::leave`] returns joins anew, rather than returning the room that left.
///
/// The actor task ends a moment after the leave returns, on another worker
/// thread, so several rounds on a multi-thread runtime make that window
/// likely but not certain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[traced_test]
async fn a_join_right_after_a_leave_joins_anew() {
    let peer = Peer::spawn().await;
    let ticket = RoomTicket::generate();
    let mut room = peer.join(&ticket, "alice").await;
    for round in 0..20 {
        room.leave().await;
        room = peer.join(&ticket, "alice").await;
        let Ok((publication, _writer)) = publish_counter(&room, "cam") else {
            panic!("round {round}: the join returned the room that left");
        };
        drop(publication);
    }
    peer.shutdown().await;
}

/// Dropping the last room handle leaves the room, which the others see at once.
///
/// Without the leave, b would list a until its lease ran out, minutes later.
#[tokio::test]
#[traced_test]
async fn dropping_the_last_handle_leaves_the_room() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    wait_for_state(&room_b, "b sees a", |state| state.members.contains_key(&a)).await;

    drop(room_a);
    wait_for_state(&room_b, "a is gone", |state| {
        !state.members.contains_key(&a)
    })
    .await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// The room service's shutdown waits for the leave of a room whose last handle dropped.
///
/// A room clears its member list once it told the others, and drops its
/// state once it stopped. A list still filled after the shutdown would mean
/// it cut the leave short.
#[tokio::test]
#[traced_test]
async fn shutdown_waits_for_a_dropped_room() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let (a, b) = (peer_a.id(), peer_b.id());
    wait_for_state(&room_a, "a sees b", |state| state.members.contains_key(&b)).await;
    let mut state_a = room_a.state();

    drop(room_a);
    step("timed out leaving", peer_a.rooms.shutdown()).await;
    let cleared = state_a.get().members.is_empty();
    assert!(cleared || !state_a.is_connected(), "a's leave is done");
    wait_for_state(&room_b, "a is gone", |state| {
        !state.members.contains_key(&a)
    })
    .await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A rejoin right after the last handle dropped waits for the old room's leave, and the others list it again.
///
/// The leave writes a's announcement as left. Written after the rejoin's
/// announcement, it would hide a from b until a's next refresh. In one
/// process the leave usually wins that race anyway, so this checks that
/// the wait finishes and its order, not the race itself.
#[tokio::test]
#[traced_test]
async fn a_rejoin_waits_for_the_dropped_room_to_leave() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let (a, b) = (peer_a.id(), peer_b.id());
    wait_for_state(&room_a, "a sees b", |state| state.members.contains_key(&b)).await;
    let ticket = room_a.ticket();
    let mut state_a = room_a.state();

    drop(room_a);
    let _room_a = peer_a.join(&ticket, "alice").await;
    let cleared = state_a.get().members.is_empty();
    assert!(
        cleared || !state_a.is_connected(),
        "the old room left first"
    );
    wait_for_state(&room_b, "b lists a again", |state| {
        state.members.contains_key(&a)
    })
    .await;

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Joining a room this node is in returns that room, so dropping either handle keeps it joined.
///
/// Two rooms of one ticket would share one peer group, and the room that
/// leaves would empty the member list of the other.
#[tokio::test]
#[traced_test]
async fn joining_a_joined_room_returns_it() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let (a, b) = (peer_a.id(), peer_b.id());
    wait_for_state(&room_a, "a sees b", |state| state.members.contains_key(&b)).await;

    let again = peer_a.join(&room_b.ticket(), "ada").await;
    drop(room_a);
    let _cam = publish_counter(&again, "cam").expect("publish");
    wait_for_state(&room_b, "b sees ada's cam", |state| {
        state.members.get(&a).is_some_and(|member| {
            member.display_name.as_deref() == Some("ada") && member.broadcasts.contains("cam")
        })
    })
    .await;
    step("b reads a's cam", room_b.subscribe(a, "cam"))
        .await
        .expect("b still reads a's room broadcast");
    assert!(
        again.state().get().members.contains_key(&b),
        "a still lists b"
    );

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// Subscribing to a peer the room does not list yet waits until it joins and publishes.
#[tokio::test]
#[traced_test]
async fn a_subscribe_waits_for_the_member_to_join() {
    let peer_a = Peer::spawn().await;
    let room_a = peer_a.join(&RoomTicket::generate(), "alice").await;
    let peer_b = Peer::spawn().await;
    let pending = tokio::spawn({
        let (room_a, b) = (room_a.clone(), peer_b.id());
        async move { room_a.subscribe(b, "cam").await }
    });
    tokio::task::yield_now().await;

    let room_b = peer_b.join(&room_a.ticket(), "bob").await;
    let _cam = publish_counter(&room_b, "cam").expect("publish");
    step("a subscribes once b joins", pending)
        .await
        .expect("the task")
        .expect("a subscribes once b is in the room");

    peer_a.shutdown().await;
    peer_b.shutdown().await;
}

/// A room keeps each member to its own room paths, so no member can forge another's broadcast.
///
/// c's grant for its session with mallory covers mallory's room paths and
/// none of b's, so a broadcast mallory announces at b's path never enters
/// c's route table.
#[tokio::test]
#[traced_test]
async fn a_member_may_publish_only_at_its_own_room_paths() {
    let (peer_b, _room_b, peer_c, room_c) = two_peers_in_room().await;
    let mallory = Peer::spawn().await;
    // Through c, so c learns of mallory from mallory itself.
    let _room_m = mallory.join(&room_c.ticket(), "mallory").await;
    let (b, m) = (peer_b.id(), mallory.id());
    wait_for_state(&room_c, "c sees mallory", |state| {
        state.members.contains_key(&m)
    })
    .await;
    let session = step(
        "timed out connecting",
        peer_c.node.connect(mallory.endpoint.addr()),
    )
    .await
    .expect("connect");
    let grant = session.grant();
    let cam = |member| room_c.path_for(member, "cam").expect("a path");
    assert!(grant.allows_publish(cam(m).as_str()), "{grant:?}");
    assert!(!grant.allows_publish(cam(b).as_str()), "{grant:?}");

    mallory.shutdown().await;
    peer_b.shutdown().await;
    peer_c.shutdown().await;
}

/// A member's subscribe to itself reads its own broadcast at once, and fails without one.
#[tokio::test]
#[traced_test]
async fn a_subscribe_to_this_member_reads_its_own_broadcast() {
    let peer = Peer::spawn().await;
    let room = peer.join(&RoomTicket::generate(), "alice").await;
    let me = peer.id();
    let err = step("a subscribes to its missing cam", room.subscribe(me, "cam"))
        .await
        .expect_err("nothing is published");
    assert!(
        matches!(err, Error::Node(iroh_live_node::Error::NoRoute { .. }, ..)),
        "{err:#}"
    );
    let _cam = publish_counter(&room, "cam").expect("publish");
    step("a reads its own cam", room.subscribe(me, "cam"))
        .await
        .expect("reads its own cam");

    peer.shutdown().await;
}

/// A member whose gossip map subscription restarts keeps its members and their broadcasts.
///
/// smol-kv ends a subscription that falls behind. The room resubscribes, and
/// the replay must neither drop a member it lists nor stop later changes.
#[tokio::test]
#[traced_test]
async fn a_room_resyncs_after_its_map_subscription_restarts() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let _cam = publish_counter(&room_b, "cam").expect("publish");
    let b = peer_b.id();
    wait_for_state(&room_a, "a sees b's cam", lists_cam(b)).await;

    // Notes whether a's member list ever loses b from here on.
    let lost_b = Arc::new(AtomicBool::new(false));
    let _watch = AbortOnDropHandle::new(tokio::spawn({
        let mut state = room_a.state();
        let lost_b = lost_b.clone();
        async move {
            loop {
                if !state.get().members.contains_key(&b) {
                    lost_b.store(true, Ordering::Relaxed);
                }
                if state.updated().await.is_err() {
                    return;
                }
            }
        }
    }));
    tokio::time::timeout(TIMEOUT, room_a.restart_map_subscription())
        .await
        .expect("the subscription never restarted");
    // A change after the restart arrives through the new subscription, maybe
    // in its replay. One made after that arrives after the replay, so the
    // resync has run by then.
    let _mic = publish_counter(&room_b, "mic").expect("publish");
    wait_for_state(&room_a, "a sees b's mic", lists(b, "mic")).await;
    let _screen = publish_counter(&room_b, "screen").expect("publish");
    let state = wait_for_state(&room_a, "a sees b's screen", lists(b, "screen")).await;
    assert!(
        lists_cam(b)(&state),
        "the resync dropped b's cam: {state:?}"
    );
    assert_eq!(state.members[&b].display_name.as_deref(), Some("bob"));
    assert!(
        !lost_b.load(Ordering::Relaxed),
        "the resync dropped b for a while"
    );

    // The room's broadcasts still resolve and play.
    let subscription = tokio::time::timeout(TIMEOUT, room_a.subscribe(b, "cam"))
        .await
        .expect("timed out subscribing")
        .expect("subscribe");
    let mut track = subscription
        .broadcast()
        .track(DATA_TRACK)
        .expect("data track")
        .subscribe(None)
        .await
        .expect("subscribe to the track")
        .ordered();
    tokio::time::timeout(TIMEOUT, track.next_group())
        .await
        .expect("timed out on a frame")
        .expect("track failed")
        .expect("track ended");

    room_b.leave().await;
    room_a.leave().await;
    peer_b.shutdown().await;
    peer_a.shutdown().await;
}

/// A message sent through one member's [`Chat`] reaches the other's, and not its own.
#[tokio::test]
#[traced_test]
async fn a_chat_message_reaches_the_other_member() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let mut chat_a = Chat::new(&room_a).expect("chat a");
    let mut chat_b = Chat::new(&room_b).expect("chat b");
    chat_b.send("hello");

    let message = tokio::time::timeout(TIMEOUT, chat_a.recv())
        .await
        .expect("timed out on the message")
        .expect("chat a closed");
    assert_eq!(message.from, peer_b.id());
    assert_eq!(message.text, "hello");
    assert!(chat_b.try_recv().is_none(), "b heard its own message");

    drop((chat_a, chat_b));
    room_b.leave().await;
    room_a.leave().await;
    peer_b.shutdown().await;
    peer_a.shutdown().await;
}

/// A member that restarts its chat reaches the other member again, over the same session.
///
/// After the member withdraws its first chat broadcast, the read of it stays
/// open over the session. So the reader has to follow the subscription to the
/// new broadcast.
#[tokio::test]
#[traced_test]
async fn a_restarted_chat_reaches_the_other_member() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let mut chat_a = Chat::new(&room_a).expect("chat a");
    let chat_b = Chat::new(&room_b).expect("chat b");
    chat_b.send("first");
    let message = tokio::time::timeout(TIMEOUT, chat_a.recv())
        .await
        .expect("timed out on the first message")
        .expect("chat a closed");
    assert_eq!(message.text, "first");

    drop(chat_b);
    let chat_b = Chat::new(&room_b).expect("chat b again");
    chat_b.send("second");
    let message = tokio::time::timeout(TIMEOUT, chat_a.recv())
        .await
        .expect("timed out on the message of the restarted chat")
        .expect("chat a closed");
    assert_eq!(message.text, "second");

    drop((chat_a, chat_b));
    room_b.leave().await;
    room_a.leave().await;
    peer_b.shutdown().await;
    peer_a.shutdown().await;
}

/// A value published with `build_value` reaches the other member, and leaves the room with its handle.
#[tokio::test]
#[traced_test]
async fn a_published_value_reaches_the_other_member() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    let status = room_a
        .publish("presence")
        .expect("joined")
        .build_value::<String>("status")
        .expect("publish");
    status
        .broadcast()
        .update(&"typing".to_owned())
        .expect("update");
    let listed = lists(a, "presence");
    wait_for_state(&room_b, "b sees a's presence", listed).await;

    let subscription = tokio::time::timeout(TIMEOUT, room_b.subscribe(a, "presence"))
        .await
        .expect("timed out subscribing")
        .expect("subscribe");
    let mut reader = subscription
        .value_track::<String>("status")
        .expect("value track");
    let value = tokio::time::timeout(TIMEOUT, reader.latest())
        .await
        .expect("timed out reading")
        .expect("read")
        .expect("a value");
    assert_eq!(value.value, "typing");
    let catalog = subscription
        .broadcast()
        .track("catalog.json")
        .expect("a lazy track")
        .subscribe(None)
        .await;
    assert!(catalog.is_err(), "the broadcast has a media catalog");

    drop(status);
    wait_for_state(&room_b, "a's presence is gone", |state| !listed(state)).await;

    drop((reader, subscription));
    room_b.leave().await;
    room_a.leave().await;
    peer_b.shutdown().await;
    peer_a.shutdown().await;
}

/// `member_values` reports a member's value as it publishes it, and the member once it stops.
#[tokio::test]
#[traced_test]
async fn read_values_follows_a_member_until_it_stops() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    let mut presence = room_b.member_values::<String>("presence", "status");
    let status = room_a
        .publish("presence")
        .expect("joined")
        .build_value::<String>("status")
        .expect("publish");
    status
        .broadcast()
        .update(&"typing".to_owned())
        .expect("update");

    let update = tokio::time::timeout(TIMEOUT, presence.recv())
        .await
        .expect("timed out on the value")
        .expect("reader closed");
    assert_eq!(update.member, a);
    assert_eq!(update.value.expect("a value").value, "typing");

    drop(status);
    let update = tokio::time::timeout(TIMEOUT, presence.recv())
        .await
        .expect("timed out on the stop")
        .expect("reader closed");
    assert_eq!(update.member, a);
    assert!(update.value.is_none(), "a stopped member reported a value");

    room_b.leave().await;
    let end = tokio::time::timeout(TIMEOUT, presence.recv())
        .await
        .expect("timed out on the end");
    assert!(end.is_none(), "the reader outlived the room");
    room_a.leave().await;
    peer_b.shutdown().await;
    peer_a.shutdown().await;
}

/// A value written as another type than the reader's.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Wire {
    Number(u32),
    Text(String),
}

/// `member_values` skips a value that does not decode and reads the next one.
#[tokio::test]
#[traced_test]
async fn read_values_skips_a_value_that_does_not_decode() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    let mut presence = room_b.member_values::<String>("presence", "status");
    let status = room_a
        .publish("presence")
        .expect("joined")
        .build_value::<Wire>("status")
        .expect("publish");
    status.broadcast().update(&Wire::Number(1)).expect("update");
    wait_for_state(&room_b, "b sees a's presence", lists(a, "presence")).await;
    // Written once the reader read the bad value, or skipped past it.
    tokio::time::sleep(Duration::from_millis(500)).await;
    status
        .broadcast()
        .update(&Wire::Text("typing".into()))
        .expect("update");

    let update = tokio::time::timeout(TIMEOUT, presence.recv())
        .await
        .expect("timed out on the value")
        .expect("reader closed");
    assert_eq!(update.member, a);
    assert_eq!(update.value.expect("a value").value, "typing");

    drop(status);
    room_b.leave().await;
    room_a.leave().await;
    peer_b.shutdown().await;
    peer_a.shutdown().await;
}

/// `member_values` reads nothing from a member whose broadcast lacks the track, and reports it once it stops.
#[tokio::test]
#[traced_test]
async fn read_values_skips_a_member_without_the_track() {
    let (peer_a, room_a, peer_b, room_b) = two_peers_in_room().await;
    let a = peer_a.id();
    let mut presence = room_b.member_values::<String>("presence", "other");
    let status = room_a
        .publish("presence")
        .expect("joined")
        .build_value::<String>("status")
        .expect("publish");
    status
        .broadcast()
        .update(&"typing".to_owned())
        .expect("update");
    wait_for_state(&room_b, "b sees a's presence", lists(a, "presence")).await;
    let early = tokio::time::timeout(Duration::from_secs(1), presence.recv()).await;
    assert!(early.is_err(), "read a value of a missing track: {early:?}");

    drop(status);
    let update = tokio::time::timeout(TIMEOUT, presence.recv())
        .await
        .expect("timed out on the stop")
        .expect("reader closed");
    assert_eq!(update.member, a);
    assert!(update.value.is_none(), "a stopped member reported a value");

    room_b.leave().await;
    room_a.leave().await;
    peer_b.shutdown().await;
    peer_a.shutdown().await;
}
