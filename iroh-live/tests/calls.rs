//! Calls between nodes, over real QUIC connections.
//!
//! The sides are bare broadcast producers, so no codec or device is involved.

use std::{collections::BTreeSet, time::Duration};

use iroh::EndpointId;
use iroh_live::{
    Audience, Grant, MediaRelayConfig, NodeConfig, PeerArea, Publication, ValueWriter, Via,
    calls::{CALL, Call, CallService, Error, HangUpReason, ring_track},
    json,
    policy::{Open, Policy},
};
use iroh_live_node::test_util::{TestNode, eventually, routed, session_with, step};
use moq_net::{
    SessionError, Timescale,
    broadcast::{self, TracksEvent},
    track,
};
use n0_tracing_test::traced_test;
use n0_watcher::{Watchable, Watcher as _};

/// A service whose side was withdrawn places no call, even to a peer that rings.
#[tokio::test]
async fn a_closed_service_places_no_calls() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    a.calls.side().close();
    step("closed", a.calls.closed()).await;
    let _ringing = ring(&b.calls, a.id());
    let result = tokio::time::timeout(Duration::from_secs(3), a.calls.call(b.id())).await;
    assert!(
        matches!(result, Ok(Err(Error::Closed { .. }))),
        "call after service closed: {result:?}"
    );
}

/// A call still waiting for its answer fails with `Closed` once the service ends.
#[tokio::test]
async fn closing_the_service_ends_a_pending_call() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let call = a.calls.call(b.id());
    tokio::pin!(call);
    tokio::select! {
        result = &mut call => panic!("early result {result:?}"),
        () = rings(&b.calls, a.id(), true) => {}
    }
    a.calls.side().close();
    let result = tokio::time::timeout(Duration::from_secs(3), &mut call).await;
    assert!(
        matches!(result, Ok(Err(Error::Closed { .. }))),
        "pending call after the service closed: {result:?}"
    );
}

/// A [`TestNode`] in the default home area, with its call service.
struct Peer {
    test: TestNode,
    calls: CallService<broadcast::Producer>,
}

impl std::ops::Deref for Peer {
    type Target = TestNode;

    fn deref(&self) -> &TestNode {
        &self.test
    }
}

impl Peer {
    /// Starts a mounted node with its call service.
    async fn start() -> Self {
        Self::start_with(iroh_live::NodeConfig::default()).await
    }

    /// Starts a mounted node with `config` and its call service.
    async fn start_with(config: NodeConfig) -> Self {
        let test = TestNode::spawn(config).await;
        let calls = CallService::new(&test.node).expect("calls");
        Self { test, calls }
    }
}

/// Starts a mounted node on the default live paths, with no call service.
async fn raw() -> TestNode {
    TestNode::spawn(iroh_live::NodeConfig::default()).await
}

/// Places a call from `a` to `b`, which answers once it rings.
async fn connect(a: &Peer, b: &Peer) -> (Call, Call) {
    let (ringing, placed) = tokio::join!(
        async {
            rings(&b.calls, a.id(), true).await;
            step("answer", b.calls.answer(a.id()))
                .await
                .expect("answer")
        },
        step("call", a.calls.call(b.id())),
    );
    (placed.expect("call"), ringing)
}

#[tokio::test]
#[traced_test]
async fn a_call_rings_answers_and_hangs_up() {
    let (a, b) = (Peer::start().await, Peer::start().await);

    let call_a = ring(&a.calls, b.id());
    rings(&b.calls, a.id(), true).await;
    assert_eq!(b.calls.ringing().get(), BTreeSet::from([a.id()]));

    let call_b = step("answer", b.calls.answer(a.id()))
        .await
        .expect("answer");
    let call_a = step("call", call_a).await.expect("task").expect("call");
    assert_eq!(call_a.peer(), b.id());
    assert_eq!(call_b.peer(), a.id());
    assert!(
        b.calls.ringing().get().is_empty(),
        "an active call is not ringing"
    );

    drop(call_a);
    assert_eq!(
        step("hang-up", call_b.ended()).await,
        HangUpReason::Withdrawn
    );

    a.shutdown().await;
    b.shutdown().await;
}

/// A call keeps this node's side published after the last service handle drops.
#[tokio::test]
#[traced_test]
async fn a_call_outlives_the_service_handle() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let side = a.calls.ticket().path().clone();
    let (call_a, _call_b) = connect(&a, &b).await;
    let Peer { test: a, calls } = a;

    drop(calls);
    assert!(
        a.node.published_paths().get().contains(&side),
        "the call keeps the side"
    );
    drop(call_a);
    assert!(
        !a.node.published_paths().get().contains(&side),
        "the last call unpublished it"
    );

    a.shutdown().await;
    b.shutdown().await;
}

/// A node on the default config places a call and, while in it, hears another admitted peer ring.
///
/// The call service reads the side of every peer with a session, so a
/// caller's side reaches the callee and rings it without any grant from the
/// callee's policy.
#[tokio::test]
#[traced_test]
async fn a_default_config_node_calls_out_and_hears_a_ring() {
    let (a, b) = (Peer::start().await, Peer::start().await);

    let (call_a, call_b) = connect(&a, &b).await;
    assert_eq!(call_a.peer(), b.id());
    assert_eq!(call_b.peer(), a.id());

    let c = Peer::start().await;
    let ringing = ring(&c.calls, a.id());
    rings(&a.calls, c.id(), true).await;
    ringing.abort();

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

/// Two nodes whose home area is another place their call sides there and connect.
#[tokio::test]
#[traced_test]
async fn a_call_connects_in_another_home_area() {
    let config = || {
        NodeConfig::default()
            .with_home_area("fleet".parse().expect("a prefix"))
            .expect("apart from live")
    };
    let (a, b) = (
        Peer::start_with(config()).await,
        Peer::start_with(config()).await,
    );
    assert_eq!(
        b.calls.ticket().path().as_str(),
        format!("fleet/{}/call", b.id())
    );
    let (call_a, call_b) = connect(&a, &b).await;
    assert_eq!(call_a.peer(), b.id());
    assert_eq!(call_b.peer(), a.id());

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn ringing_each_other_makes_one_call() {
    let (a, b) = (Peer::start().await, Peer::start().await);

    let (from_a, from_b) = tokio::join!(
        step("a calls", a.calls.call(b.id())),
        step("b calls", b.calls.call(a.id())),
    );
    let (from_a, from_b) = (from_a.expect("a's call"), from_b.expect("b's call"));
    assert_eq!(from_a.peer(), b.id());
    assert_eq!(from_b.peer(), a.id());
    assert!(a.calls.ringing().get().is_empty());
    assert!(b.calls.ringing().get().is_empty());

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_second_call_to_the_same_peer_fails() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let _calls = connect(&a, &b).await;

    let err = a.calls.call(b.id()).await.expect_err("already in a call");
    assert!(matches!(err, Error::AlreadyInCall { .. }), "{err:#}");

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn answer_requires_a_ring() {
    let (a, b) = (Peer::start().await, Peer::start().await);

    let err = a.calls.answer(b.id()).await.expect_err("nobody rings");
    assert!(matches!(err, Error::NotRinging { .. }), "{err:#}");

    a.shutdown().await;
    b.shutdown().await;
}

/// A peer that was hung up on rings again as soon as it calls again.
///
/// It calls again right after it hangs up, so its side may never leave the
/// callee in between.
#[tokio::test]
#[traced_test]
async fn a_hung_up_peer_rings_again_when_it_calls_again() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let (call_a, call_b) = connect(&a, &b).await;

    call_b.hang_up();
    assert!(
        !b.calls.ringing().get().contains(&a.id()),
        "a stays out while its old offer stands"
    );
    assert_eq!(
        step("hang-up", call_a.ended()).await,
        HangUpReason::Withdrawn
    );
    drop(call_a);
    assert!(!b.calls.ringing().get().contains(&a.id()));

    let _ringing = ring(&a.calls, b.id());
    rings(&b.calls, a.id(), true).await;

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn losing_the_session_ends_the_call_as_lost() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let (call_a, _call_b) = connect(&a, &b).await;

    for session in a.node.sessions().get() {
        session.close(SessionError::Cancel.into());
    }
    assert_eq!(step("lost", call_a.ended()).await, HangUpReason::Lost);

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_callee_that_shuts_down_is_reported_as_lost() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let (call_a, call_b) = connect(&a, &b).await;

    // b keeps its call, so its side goes only with its node.
    b.shutdown().await;
    assert_eq!(step("lost", call_a.ended()).await, HangUpReason::Lost);
    assert!(
        a.calls.ringing().get().is_empty(),
        "a lost call does not ring"
    );

    drop(call_b);
    a.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_cancelled_call_withdraws_the_ring() {
    let (a, b) = (Peer::start().await, Peer::start().await);

    let waited = tokio::time::timeout(Duration::from_millis(500), a.calls.call(b.id())).await;
    assert!(waited.is_err(), "b never answers");
    rings(&b.calls, a.id(), false).await;

    a.shutdown().await;
    b.shutdown().await;
}

/// An unanswered call fails once the session ends, even with a media relay attached.
///
/// A call reads the callee's side only over a session with the callee, so
/// the call never waits for the relay.
#[tokio::test]
#[traced_test]
async fn an_unanswered_call_fails_when_the_session_ends_despite_a_media_relay() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    // A media relay that never connects, so it never routes b's side.
    let stranger = iroh::SecretKey::generate().public();
    let url = format!("iroh://{stranger}/").parse().expect("a URL");
    let _relay = a
        .node
        .attach_relay(MediaRelayConfig::new(url))
        .expect("attach");

    let placed = ring(&a.calls, b.id());
    rings(&b.calls, a.id(), true).await;
    b.shutdown().await;

    let err = step("not answered", placed)
        .await
        .expect("task")
        .expect_err("b never answered");
    assert!(
        matches!(err, Error::NotAnswered { peer, .. } if peer == b.id()),
        "{err:?}"
    );

    a.shutdown().await;
}

/// A peer that places a call with raw node calls: its side at `call`, with a ring in the callee's track.
#[tokio::test]
#[traced_test]
async fn calls_interoperate_with_a_raw_path_caller() {
    let live_paths = PeerArea::default();
    let b = Peer::start().await;
    let test = raw().await;
    let raw = &test.node;
    // Only a side read over the caller's own session rings.
    step("dial", raw.connect(b.node.endpoint().addr()))
        .await
        .expect("dial b");
    // Unlisted, so a side that rings several peers names none of them.
    let side: Publication<ValueWriter<u64>> = raw
        .publish(CALL)
        .audience(Audience::peers([b.id()]))
        .build_with(|broadcast| {
            let track = broadcast
                .reserve_unlisted_track(ring_track(b.id()))
                .ok_or(moq_net::Error::Duplicate)?
                .accept(track::Info::default().with_timescale(Timescale::MILLI));
            ValueWriter::from_track(track, json::snapshot::Config::default())
        })
        .expect("publish the raw side");
    side.broadcast().update(&7).expect("ring b");

    rings(&b.calls, raw.id(), true).await;
    let call = step("answer", b.calls.answer(raw.id()))
        .await
        .expect("answer");
    assert_eq!(call.peer(), raw.id());

    // The raw side reads b's side once b rang it back.
    let path = live_paths.path_for(b.id(), CALL).expect("a path");
    step("raw subscribes", raw.subscribe(path).via(Via::Direct))
        .await
        .expect("raw subscribe");

    drop(side);
    test.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn calls_interoperate_with_a_raw_path_callee() {
    let live_paths = PeerArea::default();
    let a = Peer::start().await;
    let test = raw().await;
    let raw = &test.node;

    let placed = ring(&a.calls, raw.id());

    // A node without a call service hears a ring by reading the caller's
    // side, which lets the caller announce it. The read waits for the side.
    let a_side = live_paths.path_for(a.id(), CALL).expect("a path");
    let _a_side = step("ring", raw.subscribe(a_side).via(Via::Direct))
        .await
        .expect("raw reads a's side");
    let _side: Publication = raw
        .publish(CALL)
        .audience(Audience::peers([a.id()]))
        .build()
        .expect("publish the raw side");

    let call = step("call", placed).await.expect("task").expect("call");
    assert_eq!(call.peer(), raw.id());

    test.shutdown().await;
    a.shutdown().await;
}

/// Waits until `calls` lists `peer` as ringing if `ringing`, or no longer does if not.
async fn rings(calls: &CallService<broadcast::Producer>, peer: EndpointId, ringing: bool) {
    let mut watch = calls.ringing();
    step("the ring turns", async {
        while watch.get().contains(&peer) != ringing {
            watch.updated().await.expect("calls closed");
        }
    })
    .await;
}

/// A callee that admits only its contacts refuses a stranger's ring, and drops a removed contact.
#[tokio::test]
#[traced_test]
async fn a_contacts_only_callee_refuses_strangers_and_drops_removed_contacts() {
    let (alice, carol) = (Peer::start().await, Peer::start().await);
    let contacts = Watchable::new(BTreeSet::from([alice.id()]));
    let known = contacts.clone();
    let policy =
        Open(Grant::subscribe_only()).filter(move |request| known.get().contains(request.peer()));
    let bob = Peer::start_with(NodeConfig::default().with_policy(policy)).await;

    // Bob's policy refuses carol's session, so her ring never reaches him.
    let refused = step("a stranger's call", carol.calls.call(bob.id())).await;
    assert!(refused.is_err(), "a stranger's call fails");
    assert!(!bob.calls.ringing().get().contains(&carol.id()));

    // Alice is a contact, so her call goes through.
    let (call_alice, _call_bob) = connect(&alice, &bob).await;

    // Once she is no longer a contact, a re-decision closes her session.
    contacts.set(BTreeSet::new()).ok();
    bob.node.reauthorize(alice.id());
    assert_eq!(
        step("the call ends", call_alice.ended()).await,
        HangUpReason::Lost
    );
    assert!(bob.node.decided_grant(alice.id()).is_none());

    for peer in [alice, bob, carol] {
        peer.shutdown().await;
    }
}

#[tokio::test]
#[traced_test]
async fn a_call_waiting_for_an_answer_blocks_a_second_call() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let placed = ring(&a.calls, b.id());
    rings(&b.calls, a.id(), true).await;

    let err = a.calls.call(b.id()).await.expect_err("a call is under way");
    assert!(matches!(err, Error::AlreadyInCall { .. }), "{err:#}");
    let err = a
        .calls
        .answer(b.id())
        .await
        .expect_err("a call is under way");
    assert!(matches!(err, Error::AlreadyInCall { .. }), "{err:#}");

    placed.abort();
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_hung_up_peer_cannot_be_answered() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let (_call_a, call_b) = connect(&a, &b).await;

    // a's offer still stands, but b hung up on it.
    call_b.hang_up();
    let err = b.calls.answer(a.id()).await.expect_err("not ringing");
    assert!(matches!(err, Error::NotRinging { .. }), "{err:#}");

    a.shutdown().await;
    b.shutdown().await;
}

/// A call after a lost session dials anew, rather than ringing on the closing session.
#[tokio::test]
#[traced_test]
async fn a_call_after_a_lost_session_dials_again() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let (call_a, call_b) = connect(&a, &b).await;

    for session in a.node.sessions().get() {
        session.close(SessionError::Cancel.into());
    }
    assert_eq!(step("lost", call_a.ended()).await, HangUpReason::Lost);
    drop(call_a);
    drop(call_b);
    eventually("b loses its session with a", || {
        b.node
            .sessions()
            .get()
            .iter()
            .all(|session| session.peer() != a.id())
    })
    .await;

    let (again_a, again_b) = connect(&a, &b).await;
    assert_eq!(again_a.peer(), b.id());
    assert_eq!(again_b.peer(), a.id());

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn the_call_service_closes_with_its_node() {
    let a = Peer::start().await;
    let closed = {
        let calls = a.calls.clone();
        tokio::spawn(async move { calls.closed().await })
    };
    assert!(!closed.is_finished());

    a.node.shutdown().await;
    step("closed resolves", closed).await.expect("task");
    a.shutdown().await;
}

/// `next_ring` returns the peer that rings, and the ticket names this node's side.
#[tokio::test]
#[traced_test]
async fn next_ring_returns_the_caller_and_the_ticket_names_the_side() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let ticket = b.calls.ticket();
    assert_eq!(ticket.publisher(), b.id());
    assert_eq!(
        ticket.path(),
        b.node.ticket_for(b.id(), CALL).expect("a ticket").path()
    );

    let _ringing = ring(&a.calls, ticket.publisher());
    let ringing = step("b rings", b.calls.next_ring()).await;
    assert_eq!(ringing, Some(a.id()));
}

/// A media relay that announces a peer's call path never rings.
///
/// Only a read over the peer's own session rings, so a media relay cannot
/// fake a call from anyone.
#[tokio::test]
#[traced_test]
async fn a_relays_route_to_a_call_path_never_rings() {
    let a = Peer::start().await;
    let relay = raw().await;
    let mallory = iroh::SecretKey::generate().public();
    let forged = PeerArea::default().path_for(mallory, CALL).expect("a path");
    let _forged: Publication = relay
        .node
        .publish_at(forged.as_str())
        .build()
        .expect("publish");
    let _link = a
        .node
        .attach_relay(MediaRelayConfig::iroh(relay.id()))
        .expect("attach");
    routed(&a.node, forged.as_str()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !a.calls.ringing().get().contains(&mallory),
        "the relay's route rang"
    );

    relay.shutdown().await;
    a.shutdown().await;
}

/// A media relay that announces a caller's own call path neither rings for it nor keeps it ringing.
///
/// The relay's copy of the side rings the callee. Only the caller's read
/// over its own session rings, and its hang-up ends the ring while the
/// relay's route stands.
#[tokio::test]
#[traced_test]
async fn a_relays_route_to_a_callers_path_neither_rings_nor_keeps_it_ringing() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let relay = raw().await;
    let path = a.calls.ticket().path().clone();
    let forged: Publication<ValueWriter<u64>> = relay
        .node
        .publish_at(path.as_str())
        .build_value(&ring_track(b.id()))
        .expect("publish");
    forged.broadcast().update(&7).expect("a forged ring");
    let _link = b
        .node
        .attach_relay(MediaRelayConfig::iroh(relay.id()))
        .expect("attach");
    routed(&b.node, path.as_str()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !b.calls.ringing().get().contains(&a.id()),
        "the relay's route rang"
    );

    let placed = ring(&a.calls, b.id());
    rings(&b.calls, a.id(), true).await;
    placed.abort();
    rings(&b.calls, a.id(), false).await;

    relay.shutdown().await;
    a.shutdown().await;
    b.shutdown().await;
}

/// A callee finds no ring in the side's listing, and a probe of another callee's track reads only its newest value.
///
/// The probe reads no earlier value, though the group starts still date the
/// rings, as [`ring_track`] says.
#[tokio::test]
#[traced_test]
async fn a_callee_reads_no_earlier_value_of_another_callees_ring() {
    let (a, b, c) = (
        Peer::start().await,
        Peer::start().await,
        Peer::start().await,
    );
    for _ in 0..3 {
        let placed = ring(&a.calls, b.id());
        rings(&b.calls, a.id(), true).await;
        placed.abort();
        rings(&b.calls, a.id(), false).await;
    }
    let _ringing = ring(&a.calls, c.id());
    rings(&c.calls, a.id(), true).await;
    let side = step(
        "c reads a's side",
        c.node
            .subscribe(a.calls.ticket().path().clone())
            .via(Via::Direct),
    )
    .await
    .expect("subscribe");
    let side = side.broadcast();

    let mut listing = side.tracks().expect("a listing");
    loop {
        match step("the listing", listing.next())
            .await
            .expect("a listing")
        {
            Some(TracksEvent::Added { name, .. }) => {
                assert!(!name.starts_with("rings/"), "the listing names {name}");
            }
            Some(TracksEvent::Synced) | None => break,
            Some(_) => {}
        }
    }

    // From the oldest group a holds, which is all a reader may ask for.
    let probe = side.track(&ring_track(b.id())).expect("a track");
    let mut probe = step(
        "c probes b's ring",
        probe.subscribe(track::Subscription::default().with_ranges([track::Range::ALL])),
    )
    .await
    .expect("subscribe");
    let mut values = Vec::new();
    let quiet = Duration::from_millis(500);
    while let Ok(Ok(Some(mut group))) = tokio::time::timeout(quiet, probe.recv_group()).await {
        while let Ok(Ok(Some(frame))) = tokio::time::timeout(quiet, group.read_frame()).await {
            values.push(String::from_utf8_lossy(&frame.payload).into_owned());
        }
    }
    assert_eq!(values, ["null"], "c read more than b's current ring");

    for peer in [a, b, c] {
        peer.shutdown().await;
    }
}

/// A peer this node answered leaves no ring track once its call ended and its session closed, and rings again later.
///
/// Peers with fresh keys that call a node that answers everyone so leave
/// nothing behind.
#[tokio::test]
#[traced_test]
async fn an_answered_peer_that_left_leaves_no_ring_track() {
    let (a, b) = (Peer::start().await, Peer::start().await);
    let side = a.calls.side().consume();
    let held = || side.track(&ring_track(b.id())).is_ok();
    let (call_b, call_a) = connect(&b, &a).await;
    assert!(held(), "the answer made b's ring track");

    drop(call_a);
    assert_eq!(
        step("hang-up", call_b.ended()).await,
        HangUpReason::Withdrawn
    );
    drop(call_b);
    assert!(held(), "the open session keeps the track");
    for session in a.node.sessions().get() {
        session.close(SessionError::Cancel.into());
    }
    eventually("a drops b's ring track", || !held()).await;

    let (again_b, again_a) = connect(&b, &a).await;
    assert_eq!(again_a.peer(), b.id());
    assert_eq!(again_b.peer(), a.id());
    assert!(held(), "the second answer made the track again");

    a.shutdown().await;
    b.shutdown().await;
}

/// A node in the media relay role drops the ring track of a peer it called once the call and the session ended.
#[tokio::test]
#[traced_test]
async fn a_media_relay_node_drops_the_ring_track_of_a_peer_it_called() {
    let a = Peer::start_with(NodeConfig::default().with_media_relay_role()).await;
    let b = Peer::start().await;
    let side = a.calls.side().consume();
    let held = || side.track(&ring_track(b.id())).is_ok();
    let placed = ring(&a.calls, b.id());
    let session = step("a dials b", session_with(&a.node, b.id())).await;
    assert!(held(), "the call made b's ring track");
    // Dropping the call hangs up before the aborted task completes.
    placed.abort();
    assert!(
        step("hang up", placed)
            .await
            .is_err_and(|err| err.is_cancelled())
    );
    assert!(held(), "the open session keeps the track");

    session.close(SessionError::Cancel.into());
    eventually("a drops b's ring track", || !held()).await;

    a.shutdown().await;
    b.shutdown().await;
}

/// A node without a call service takes no call side, and a dropped service stops taking them.
///
/// A default node lets a peer announce only what it reads, so a ring reaches
/// it only while its call service reads the peer's side.
#[tokio::test]
#[traced_test]
async fn only_a_running_call_service_takes_rings() {
    let a = Peer::start().await;
    let b = raw().await;
    let a_side = a.calls.ticket().path().clone();
    let _ringing = ring(&a.calls, b.id());
    let session = step("a dials b", session_with(&b.node, a.id())).await;
    assert!(!session.grant().allows_publish(a_side.as_str()));
    let routed_without =
        tokio::time::timeout(Duration::from_millis(500), routed(&b.node, a_side.as_str())).await;
    assert!(routed_without.is_err(), "a's side reached b unasked");

    // A call service on b reads a's side, so it rings.
    let calls: CallService<broadcast::Producer> = CallService::new(&b.node).expect("calls");
    rings(&calls, a.id(), true).await;
    assert!(session.grant().allows_publish(a_side.as_str()));

    // Dropping the service ends its reads, and a's side may no longer reach b.
    drop(calls);
    eventually("b no longer takes a's side", || {
        !session.grant().allows_publish(a_side.as_str())
    })
    .await;

    a.shutdown().await;
    b.shutdown().await;
}

/// Rings `peer` from `calls` with a call that waits for the answer in the background.
fn ring(
    calls: &CallService<broadcast::Producer>,
    peer: EndpointId,
) -> tokio::task::JoinHandle<Result<Call, Error>> {
    let calls = calls.clone();
    tokio::spawn(async move { calls.call(peer).await })
}
