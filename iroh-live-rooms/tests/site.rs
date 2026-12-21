//! Site forwarding in rooms: the hints travel over the room's gossip.
//!
//! [`Lab`] names sites and admits members, independent of the machine's addresses.

mod common;

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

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

/// A site rule that names the site, and admits every member it does not refuse while this node holds a connection with it.
#[derive(Debug, Clone)]
struct Lab {
    site: &'static str,
    /// The members the application stopped trusting, such as an ingress it saw stall.
    refused: Arc<Mutex<BTreeSet<EndpointId>>>,
}

impl Lab {
    /// Returns the rule of a node at site `site`.
    fn at(site: &'static str) -> Self {
        Self {
            site,
            refused: Arc::default(),
        }
    }
}

impl SiteRule for Lab {
    fn local_site(&self, ctx: &SiteContext<'_>) -> Option<SiteId> {
        Some(SiteId::named(ctx.root(), self.site))
    }

    fn shares_site(&self, peer: EndpointId, link: &LinkView<'_>, _ctx: &SiteContext<'_>) -> bool {
        !self.refused.lock().expect("poisoned").contains(&peer) && link.selected().is_some()
    }
}

/// Returns join options with site forwarding on, under `rule`.
fn under(rule: Lab) -> JoinOptions {
    JoinOptions::default()
        .with_site_forwarding(true)
        .with_site_rule(rule)
}

/// Returns join options with site forwarding on, at site `site`.
fn at(site: &'static str) -> JoinOptions {
    under(Lab::at(site))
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
    read_frame(&subscription).await;
    subscription
}

/// Reads one frame of the `cam` broadcast `subscription` serves now.
async fn read_frame(subscription: &Subscription) {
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
}

/// Returns the peer of the session serving `read`.
fn served_by(read: &Subscription) -> Option<EndpointId> {
    read.session().map(|session| session.peer())
}

/// Waits until the session with `peer` serves `read`, as the reader's plan settles.
async fn wait_served_by(read: &Subscription, peer: EndpointId, what: &str) {
    tokio::time::timeout(SETTLE, async {
        while served_by(read) != Some(peer) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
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

/// Waits until alice and bob share the lab and one of them pulls carol, and reports whether alice does.
async fn alice_pulls_carol(rooms: [&Room; 3], [a, b, c]: [EndpointId; 3]) -> bool {
    let [room_a, room_b, room_c] = rooms;
    // Carol offers her cam only to the members she knows of.
    wait_for_members(room_a, &[b, c]).await;
    wait_for_members(room_b, &[a, c]).await;
    wait_for_members(room_c, &[a, b]).await;
    wait_for_site(room_a, &[b]).await;
    wait_for_site(room_b, &[a]).await;
    wait_for_site(room_c, &[]).await;
    tokio::time::timeout(SETTLE, async {
        let pulls = |room: &Room| room.site().get().ingress_for.contains(&c);
        while pulls(room_a) == pulls(room_b) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for one member at the lab to pull carol");
    room_a.site().get().ingress_for.contains(&c)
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
    let (ingress, ingress_room, other, other_room) =
        match alice_pulls_carol([&room_a, &room_b, &room_c], [a, b, c]).await {
            true => (&alice, &room_a, &bob, &room_b),
            false => (&bob, &room_b, &alice, &room_a),
        };

    let direct = read_cam(ingress_room, c).await;
    assert_eq!(served_by(&direct), Some(c));
    let through = read_cam(other_room, c).await;
    assert_eq!(
        served_by(&through),
        Some(ingress.id()),
        "the other member reads carol through the ingress"
    );
    assert!(!has_session(other, c), "only the ingress talks to carol");

    drop((through, direct));
    for peer in [alice, bob, carol] {
        peer.shutdown().await;
    }
}

/// A member whose rule refuses its ingress for a remote member reads that member directly once it asks the rule again.
///
/// This is how a room gets away from an ingress that stalls a remote
/// member's broadcasts, chat and values included, which no read notices by
/// itself.
#[tokio::test]
#[traced_test]
async fn a_rechecked_rule_moves_a_read_off_a_refused_ingress() {
    let (rule_a, rule_b) = (Lab::at("lab"), Lab::at("lab"));
    let alice = Peer::spawn().await;
    let room_a = alice
        .join_with(&RoomTicket::generate(), "alice", under(rule_a.clone()))
        .await;
    let ticket = room_a.ticket();
    let bob = Peer::spawn().await;
    let room_b = bob.join_with(&ticket, "bob", under(rule_b.clone())).await;
    let carol = Peer::spawn().await;
    let room_c = carol.join_with(&ticket, "carol", at("home")).await;
    let (a, b, c) = (alice.id(), bob.id(), carol.id());

    let _cam = publish_cam(&room_c);
    let (ingress, reader, rule) =
        match alice_pulls_carol([&room_a, &room_b, &room_c], [a, b, c]).await {
            true => (a, &room_b, &rule_b),
            false => (b, &room_a, &rule_a),
        };
    let read = read_cam(reader, c).await;
    wait_served_by(&read, ingress, "the read takes the ingress").await;

    rule.refused.lock().expect("poisoned").insert(ingress);
    reader.recheck_sites();
    wait_for_site(reader, &[]).await;
    tokio::time::timeout(TIMEOUT, async {
        while served_by(&read) != Some(c) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out: the read moves to carol");
    read_frame(&read).await;

    drop(read);
    for peer in [alice, bob, carol] {
        peer.shutdown().await;
    }
}

/// A member that leaves and joins again without site forwarding is read directly, not by the hint of its earlier join.
///
/// That hint let the member be forwarded, and the gossip map keeps it until
/// it expires, minutes after the leave.
#[tokio::test]
#[traced_test]
async fn a_member_that_rejoins_without_site_forwarding_is_read_directly() {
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

    let cam = publish_cam(&room_c);
    let (ingress, reader) = match alice_pulls_carol([&room_a, &room_b, &room_c], [a, b, c]).await {
        true => (a, &room_b),
        false => (b, &room_a),
    };
    let read = read_cam(reader, c).await;
    wait_served_by(&read, ingress, "the read takes the ingress").await;

    drop((read, cam));
    room_c.leave().await;
    drop(room_c);
    let room_c = carol.join(&ticket, "carol").await;
    let _cam = publish_cam(&room_c);
    // Carol offers her cam only to the members she knows of.
    wait_for_members(&room_c, &[a, b]).await;
    for room in [&room_a, &room_b] {
        let read = read_cam(room, c).await;
        tokio::time::timeout(SETTLE, async {
            while served_by(&read) != Some(c) || room.site().get().ingress_for.contains(&c) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out: the lab reads carol directly, and nobody pulls her");
        read_frame(&read).await;
    }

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
