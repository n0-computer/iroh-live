//! Site forwarding in rooms: the hints travel over the room's gossip.
//!
//! [`Lab`] names sites and admits members, independent of the machine's addresses.

mod common;

use std::{collections::BTreeSet, time::Duration};

use common::{Peer, TIMEOUT};
use iroh::EndpointId;
use iroh_live_node::{
    Subscription,
    site::{LinkView, SiteContext, SiteId, SiteRule},
};
use iroh_live_rooms::{JoinOptions, Room, RoomTicket};
use moq_net::Timestamp;
use n0_future::task::AbortOnDropHandle;
use n0_tracing_test::traced_test;
use n0_watcher::Watcher as _;

/// How long a test waits for the room's gossip to carry a value to every member.
///
/// With three members, a value written before the gossip neighbours are up
/// can miss one of them until the next refresh, 30 seconds later: the
/// gossip map resends it to new neighbours with the same bytes, which the
/// gossip drops as a duplicate.
const SETTLE: Duration = Duration::from_secs(45);

/// A site rule that names the site, and admits every member while this node holds a connection with it.
#[derive(Debug, Clone)]
struct Lab(&'static str);

impl SiteRule for Lab {
    fn local_site(&self, ctx: &SiteContext<'_>) -> Option<SiteId> {
        Some(SiteId::named(ctx.root(), self.0))
    }

    fn shares_site(&self, _peer: EndpointId, link: &LinkView<'_>, _ctx: &SiteContext<'_>) -> bool {
        link.selected().is_some()
    }
}

/// Returns join options with site forwarding on, at site `site`.
fn at(site: &'static str) -> JoinOptions {
    JoinOptions::default()
        .with_site_forwarding(true)
        .with_site_rule(Lab(site))
}

/// Publishes a `cam` broadcast into `room` whose `data` track writes a counter.
fn publish_cam(room: &Room) -> (iroh_live_node::Publication, AbortOnDropHandle<()>) {
    let publication: iroh_live_node::Publication = room
        .publish("cam")
        .expect("publish")
        .build()
        .expect("build");
    let mut track = publication
        .broadcast()
        .create_track(
            "data",
            moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
        )
        .expect("data track");
    let writer = tokio::spawn(async move {
        for counter in 0u32.. {
            let frame = moq_net::frame::Frame::new(
                Timestamp::from(moq_net::clock::Instant::now()),
                counter.to_be_bytes().to_vec(),
            );
            if track.write_frame(frame).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    (publication, AbortOnDropHandle::new(writer))
}

/// Subscribes to `member`'s `cam` in `room` and reads one frame of it.
async fn read_cam(room: &Room, member: EndpointId) -> Subscription {
    let mut state = room.state();
    tokio::time::timeout(SETTLE, async {
        while !state
            .get()
            .members
            .get(&member)
            .is_some_and(|known| known.broadcasts.contains("cam"))
        {
            state.updated().await.expect("room gone");
        }
    })
    .await
    .expect("timed out waiting for the member's cam");
    let subscription = tokio::time::timeout(TIMEOUT, room.subscribe(member, "cam"))
        .await
        .expect("timed out subscribing")
        .expect("subscribe");
    let mut track = subscription
        .broadcast()
        .track("data")
        .expect("data track")
        .subscribe(None)
        .await
        .expect("subscribe to the track")
        .ordered();
    let mut group = tokio::time::timeout(TIMEOUT, track.next_group())
        .await
        .expect("timed out on a frame")
        .expect("track failed")
        .expect("track ended");
    group.read_frame().await.expect("group").expect("a frame");
    subscription
}

/// Waits until `room` lists `members`.
async fn wait_for_members(room: &Room, members: &[EndpointId]) {
    let mut state = room.state();
    tokio::time::timeout(SETTLE, async {
        while !members
            .iter()
            .all(|member| state.get().members.contains_key(member))
        {
            state.updated().await.expect("room gone");
        }
    })
    .await
    .expect("timed out waiting for the members");
}

/// Waits until `room`'s site plan lists exactly `members` at its site.
async fn wait_for_site(room: &Room, members: &[EndpointId]) {
    let expected: BTreeSet<EndpointId> = members.iter().copied().collect();
    let mut site = room.site();
    tokio::time::timeout(SETTLE, async {
        while site.get().members != expected {
            site.updated().await.expect("room gone");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for the site members {expected:?}"));
}

/// Reports whether `peer` holds a session with `other`.
fn has_session(peer: &Peer, other: EndpointId) -> bool {
    peer.node
        .sessions()
        .get()
        .iter()
        .any(|session| session.peer() == other)
}

/// Members at one site find each other from hints on the gossip, and read a remote member through one of them.
#[tokio::test]
#[traced_test]
async fn a_room_reads_a_remote_member_through_one_member_at_the_site() {
    let alice = Peer::spawn().await;
    let room_a = alice
        .join_with(&RoomTicket::generate(), "alice", at("lab"))
        .await;
    let ticket = room_a.ticket();
    let bob = Peer::spawn().await;
    let room_b = bob.join_with(&ticket, "bob", at("lab")).await;
    let carol = Peer::spawn().await;
    let room_c = carol.join_with(&ticket, "carol", at("home")).await;
    let (a, b, c) = (alice.id(), bob.id(), carol.id());

    let _cam = publish_cam(&room_c);
    // Carol offers her cam only to the members she knows of.
    wait_for_members(&room_a, &[b, c]).await;
    wait_for_members(&room_b, &[a, c]).await;
    wait_for_members(&room_c, &[a, b]).await;
    wait_for_site(&room_a, &[b]).await;
    wait_for_site(&room_b, &[a]).await;
    wait_for_site(&room_c, &[]).await;
    tokio::time::timeout(SETTLE, async {
        let pulls = |room: &Room| room.site().get().ingress_for.contains(&c);
        while pulls(&room_a) == pulls(&room_b) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for one member at the lab to pull carol");
    let (ingress, ingress_room, other, other_room) =
        match room_a.site().get().ingress_for.contains(&c) {
            true => (&alice, &room_a, &bob, &room_b),
            false => (&bob, &room_b, &alice, &room_a),
        };

    let direct = read_cam(ingress_room, c).await;
    assert_eq!(direct.session().map(|session| session.peer()), Some(c));
    let through = read_cam(other_room, c).await;
    assert_eq!(
        through.session().map(|session| session.peer()),
        Some(ingress.id()),
        "the other member reads carol through the ingress"
    );
    assert!(!has_session(other, c), "only the ingress talks to carol");

    drop((through, direct));
    for peer in [alice, bob, carol] {
        peer.shutdown().await;
    }
}

/// A member that leaves drops out of the others' site plan.
#[tokio::test]
#[traced_test]
async fn leaving_takes_a_member_out_of_the_site() {
    let alice = Peer::spawn().await;
    let room_a = alice
        .join_with(&RoomTicket::generate(), "alice", at("lab"))
        .await;
    let bob = Peer::spawn().await;
    let room_b = bob.join_with(&room_a.ticket(), "bob", at("lab")).await;
    wait_for_site(&room_a, &[bob.id()]).await;
    // Bob's leave reaches alice over the gossip only once bob has a gossip
    // neighbour, which his seeing alice shows.
    wait_for_site(&room_b, &[alice.id()]).await;

    room_b.leave().await;
    wait_for_site(&room_a, &[]).await;

    alice.shutdown().await;
    bob.shutdown().await;
}

/// A member without site forwarding and one with it read each other directly.
#[tokio::test]
#[traced_test]
async fn members_with_different_settings_read_each_other() {
    let alice = Peer::spawn().await;
    let room_a = alice
        .join_with(&RoomTicket::generate(), "alice", at("lab"))
        .await;
    let bob = Peer::spawn().await;
    let room_b = bob.join(&room_a.ticket(), "bob").await;
    assert_eq!(
        room_b.site().get(),
        Default::default(),
        "no plan without site forwarding"
    );
    let _cam_a = publish_cam(&room_a);
    let _cam_b = publish_cam(&room_b);

    let read_a = read_cam(&room_b, alice.id()).await;
    let read_b = read_cam(&room_a, bob.id()).await;
    assert_eq!(
        read_a.session().map(|session| session.peer()),
        Some(alice.id())
    );
    assert_eq!(
        read_b.session().map(|session| session.peer()),
        Some(bob.id())
    );
    assert!(room_a.site().get().members.is_empty(), "bob plans nothing");

    drop((read_a, read_b));
    alice.shutdown().await;
    bob.shutdown().await;
}
