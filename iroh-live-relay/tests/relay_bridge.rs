//! The relay's bridging, pulls and admission, over real connections.
//!
//! Endpoints use `MinimalPreset` and a shared `MemoryLookup`, so no test
//! needs network discovery. Each test binds its own relay and endpoints, on
//! random ports and with fresh keys, and each endpoint has its own entry in
//! the lookup. The tests therefore share nothing and run in parallel.

mod common;

use std::{
    collections::BTreeSet,
    future::IntoFuture,
    sync::Arc,
    time::{Duration, SystemTime},
};

use iroh::protocol::AcceptError;
use iroh_live::media::{
    PlayerConfig, SubscriptionExt, VideoEncoding, VideoRendition, VideoSource, video,
};
use iroh_live_node::{
    Audience, Error, LinkKind, MediaRelayConfig, MediaRelayMode, MediaRelayStatus, PeerArea,
    PeerAreas, Refusal, Via,
    test_util::{TIMEOUT, TestNode, announcement, endpoint, retracted, step},
};
use iroh_live_relay::{
    Config, OwnPathsFor, Relay,
    pull::{Client, Pulls},
};
use moq_auth::{Algorithm, Key, KeySet};
use moq_ext_access::policy::{
    Chain, Closed, Decision, DynPolicy, MoqCapability, PeerRequest, Policy,
};
use moq_net::{SessionError, origin};
use moq_relay::cluster::Cluster;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watcher;
use tempfile::NamedTempFile;
use tracing::info;

use self::common::*;

/// Resolves the broadcast behind the next announcement on `origin`.
async fn next_announced(
    origin: &origin::Producer,
    expect: &str,
) -> (String, moq_net::broadcast::Consumer) {
    let consumer = origin.consume();
    let mut announcements = consumer.announced();
    let update = tokio::time::timeout(TIMEOUT, announcements.next())
        .await
        .unwrap_or_else(|_| panic!("announce timeout: {expect}"))
        .expect("closed");
    let path = announcement(&update).0.prefix.as_str().to_owned();
    let broadcast = step(
        "resolve timeout",
        routed_broadcast(&consumer, path.as_str()),
    )
    .await
    .expect("resolve");
    (path, broadcast)
}

/// Waits until `path` is announced on `origin`, and resolves it.
async fn announced_at(origin: &origin::Producer, path: &str) -> moq_net::broadcast::Consumer {
    let consumer = origin.consume();
    tokio::time::timeout(TIMEOUT, routed_broadcast(&consumer, path))
        .await
        .unwrap_or_else(|_| panic!("{path} was never announced"))
        .expect("resolve")
}

/// Returns the path of `peer`'s broadcast `name` under the default live paths.
fn live_path(peer: iroh::EndpointId, name: &str) -> String {
    PeerArea::default()
        .path_for(peer, name)
        .expect("a valid broadcast name")
        .to_string()
}

/// Publishes a generated video broadcast as `name` on `node`.
///
/// The broadcast stays published while the returned publication lives.
fn publish_video(
    node: &iroh_live::Node,
    name: &str,
) -> iroh_live::Publication<iroh_live::media::LocalBroadcast> {
    let publication: iroh_live::Publication<iroh_live::media::LocalBroadcast> =
        node.publish(name).build().expect("publish");
    let broadcast = publication.broadcast();
    let source = VideoSource::test_pattern(
        video::Size::new(320, 240),
        video::FrameRate::new(30, 1).expect("a valid rate"),
    )
    .expect("the pattern thread starts");
    broadcast
        .set_video(source, VideoEncoding::single(VideoRendition::new("video")))
        .expect("set video");
    publication
}

/// Reads the first frame of the latest group on `track`.
async fn first_frame(
    broadcast: &moq_net::broadcast::Consumer,
    track: &str,
) -> moq_net::frame::Frame {
    let track = broadcast.track(track).expect("track");
    let mut subscriber = step("subscribe timeout", track.subscribe(None))
        .await
        .expect("subscribe");
    let mut group = step("group timeout", subscriber.recv_group())
        .await
        .expect("group err")
        .expect("group closed");
    step("frame timeout", group.read_frame())
        .await
        .expect("frame err")
        .expect("frame closed")
}

/// One end of a connection to the relay.
#[derive(Debug, Clone, Copy)]
enum End {
    /// A moq-tokio client over noq, as a browser dials.
    Noq,
    /// An iroh-live node.
    Iroh,
}

/// The hang catalog a noq publisher writes: one 320x240 H.264 rendition.
const NOQ_CATALOG: &[u8] = br#"{"video":{"renditions":{"video/h264":{"codec":"avc1.64001f","codedWidth":320,"codedHeight":240,"bitrate":500000,"framerate":30}}}}"#;

/// A broadcast crosses the relay from either kind of publisher to either kind of subscriber.
#[tokio::test]
async fn the_relay_bridges_noq_and_iroh_both_ways() {
    let _ = tracing_subscriber::fmt::try_init();
    for publisher in [End::Noq, End::Iroh] {
        for subscriber in [End::Noq, End::Iroh] {
            info!(?publisher, ?subscriber, "bridging through a new relay");
            bridge(publisher, subscriber).await;
        }
    }
}

/// Publishes into a new relay from `publisher`, and reads the broadcast back from `subscriber`.
async fn bridge(publisher: End, subscriber: End) {
    let relay = TestRelay::open().start().await;
    let (path, published) = publish_into(&relay, publisher).await;
    routed(&relay.cluster.origin.consume(), &path).await;

    match subscriber {
        End::Noq => {
            let sub_origin = moq_tokio::origin::spawn();
            let _session = established(
                noq_client()
                    .with_subscriber(sub_origin.clone())
                    .connect(relay.url()),
            )
            .await;
            let (announced, broadcast) = next_announced(&sub_origin, &path).await;
            assert_eq!(announced, path);
            let catalog = first_frame(&broadcast, "catalog.json").await;
            if let End::Noq = publisher {
                assert_eq!(&catalog.payload[..], NOQ_CATALOG);
            }
        }
        End::Iroh => {
            let sub_ep = endpoint().await;
            let node = iroh_live::Node::new(sub_ep.clone(), iroh_live::NodeConfig::default());
            let _link = node
                .attach_relay(MediaRelayConfig::iroh(relay.iroh_id))
                .expect("attach");
            let broadcast = step("subscribe timeout", async {
                let subscription = node.subscribe(path.as_str()).via(Via::Relays).await?;
                Ok::<_, iroh_live::node::Error>(subscription.remote_broadcast())
            })
            .await
            .expect("subscribe");

            // The catalog arriving and parsing proves the bridge carried the
            // broadcast itself, not only its route.
            let mut catalog = broadcast.catalog();
            let parsed = step("no catalog arrived", catalog.wait_for(Option::is_some))
                .await
                .expect("the broadcast ended")
                .clone()
                .expect("a catalog");
            let video = &parsed.video.renditions;
            assert_eq!(video.len(), 1, "the bridged catalog: {video:?}");
            match publisher {
                End::Noq => assert_eq!(video["video/h264"].coded_height, Some(240)),
                End::Iroh => {
                    let player = broadcast.play(PlayerConfig::default()).expect("play");
                    let frame = step("timeout", player.video_frames().next())
                        .await
                        .expect("closed");
                    let size = frame.size();
                    assert!(size.width > 0 && size.height > 0);
                }
            }
            drop(broadcast);
            node.shutdown().await;
            sub_ep.close().await;
        }
    }
    drop(published);
}

/// Publishes a broadcast into `relay` from a client of kind `end`.
///
/// Returns the broadcast's path, and what keeps it published.
async fn publish_into(relay: &TestRelay, end: End) -> (String, Box<dyn std::any::Any>) {
    match end {
        End::Noq => {
            let origin = moq_tokio::origin::spawn();
            let broadcast = origin
                .route("anon/browser-stream", origin::RouteOptions::default())
                .expect("broadcast");
            // The track producers stay alive with the broadcast, or the tracks end.
            let tracks: Vec<_> = [
                ("catalog.json", NOQ_CATALOG),
                ("video/h264", b"keyframe-data".as_slice()),
            ]
            .into_iter()
            .map(|(name, payload)| {
                let track = broadcast
                    .broadcast()
                    .create_track(name, timed())
                    .expect("track");
                let group = track
                    .append_group(moq_net::frame::Frame::new(
                        moq_net::Timestamp::ZERO,
                        payload,
                    ))
                    .expect("group");
                group.finish().expect("finish");
                track
            })
            .collect();
            let session = established(
                noq_client()
                    .with_publisher(origin.consume())
                    .connect(relay.url()),
            )
            .await;
            (
                "anon/browser-stream".to_owned(),
                Box::new((origin, broadcast, tracks, session)),
            )
        }
        End::Iroh => {
            let node = TestNode::spawn(iroh_live::NodeConfig::default()).await;
            let broadcast = publish_video(&node.node, "relay-test");
            let session = step("timeout", node.node.connect(relay.iroh_id))
                .await
                .expect("connect");
            // The path that names the publisher, as on a direct session.
            let path = live_path(node.id(), "relay-test");
            (path, Box::new((node, broadcast, session)))
        }
    }
}

/// A noq subscriber reads a broadcast the relay pulls from a ticket.
#[tokio::test]
async fn pull_remote_broadcast_via_ticket() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("remote-stream").await;

    // Subscriber: noq, standing in for a browser, which dials the ticket as
    // its path and watches the broadcast at its root.
    let local_name = ticket.to_string();
    let sub_origin = moq_tokio::origin::spawn();
    let mut url = relay.url();
    url.set_path(&local_name);
    let _sub_session = established(
        noq_client()
            .with_subscriber(sub_origin.clone())
            .connect(url),
    )
    .await;

    // The pulled broadcast, read without a copy at the name it asked for.
    let bc = announced_at(&sub_origin, "").await;
    let _frame = first_frame(&bc, "catalog.json").await;
    info!("pull mode test: received catalog from pulled broadcast");

    drop(_sub_session);
    drop(broadcast);
    publisher.shutdown().await;
}

/// A relay link over iroh requests the path of its URL, so the relay pulls the ticket it names.
#[tokio::test]
async fn an_iroh_relay_url_requests_its_path() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("by-path").await;
    let name = ticket.to_string();

    let (endpoint, node) = relay_node().await;
    let url = format!("iroh://{}/{name}", relay.iroh_id)
        .parse()
        .expect("a valid URL");
    let link = node
        .attach_relay(MediaRelayConfig::new(url))
        .expect("attach");
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, true).await,
        "the relay did not pull the ticket the link URL names",
    );

    link.detach().await;
    node.shutdown().await;
    endpoint.close().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A browser that dials a ticket holds a pull of it until its session ends.
#[tokio::test]
async fn a_browser_that_dials_a_ticket_holds_its_pull() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("dialed").await;
    let name = ticket.to_string();

    let sub_origin = moq_tokio::origin::spawn();
    let mut url = relay.url();
    url.set_path(&name);
    let session = established(
        noq_client()
            .with_subscriber(sub_origin.clone())
            .connect(url),
    )
    .await;
    let bc = announced_at(&sub_origin, "").await;
    let _frame = first_frame(&bc, "catalog.json").await;

    // Past the linger window, the live session still holds the pull. The
    // sleep is the span under test: nothing marks a retirement that does not
    // happen.
    tokio::time::sleep(PULL_LINGER * 3).await;
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, true).await,
        "the pull retired while the browser session ran",
    );

    // The pull retires a linger window after the session that held it ends.
    drop(session);
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, false).await,
        "the pull outlived the browser session that dialed it",
    );

    drop(broadcast);
    publisher.shutdown().await;
}

/// Starts an iroh publisher with a video broadcast, and returns a ticket to it.
async fn start_publisher(
    name: &str,
) -> (
    TestNode,
    iroh_live::Publication<iroh_live::media::LocalBroadcast>,
    iroh_live::BroadcastTicket,
) {
    let node = TestNode::spawn(iroh_live::NodeConfig::default()).await;
    let broadcast = publish_video(&node.node, name);
    let ticket = PeerArea::default()
        .ticket_for(node.id(), name)
        .expect("a valid broadcast name");
    (node, broadcast, ticket)
}

/// Waits until `node` has no session with `peer`, and panics with `what` after [`TIMEOUT`].
async fn session_closed(node: &iroh_live::Node, peer: iroh::EndpointId, what: &str) {
    let mut sessions = node.sessions();
    tokio::time::timeout(TIMEOUT, async {
        while sessions.get().iter().any(|session| session.peer() == peer) {
            sessions.updated().await.expect("node gone");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

/// Returns the cluster as a session that named the ticket `name` reads it.
fn pulled(cluster: &Cluster, name: &str) -> Cluster {
    let ticket = name.parse().expect("a ticket");
    iroh_live_relay::pull::mounted(cluster, name, &ticket).expect("a ticket the cluster mounts")
}

/// Waits until `name` has a route in `cluster` if `present`, or has none if not.
///
/// Returns `false` if that does not happen within [`TIMEOUT`].
async fn wait_for_broadcast(cluster: &Cluster, name: &str, present: bool) -> bool {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let consumer = cluster.origin.consume();
    loop {
        let found =
            tokio::time::timeout(Duration::from_millis(50), routed_broadcast(&consumer, name))
                .await
                .ok()
                .and_then(Result::ok)
                .is_some();
        if found == present {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A pull is announced under the name the client asked for.
///
/// A subscriber is announced only the exact path it subscribed to.
#[tokio::test]
async fn a_pull_is_announced_under_the_name_that_was_asked_for() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (publisher, broadcast, ticket) = start_publisher("spelling").await;

    let canonical = ticket.to_string();
    // The scheme is case-insensitive, so this is another spelling of the ticket.
    let bare = canonical
        .strip_prefix("ilv1:")
        .map(|rest| format!("ILV1:{rest}"))
        .expect("a ticket serializes with its scheme");
    assert_ne!(bare, canonical);

    let pulls = Pulls::new(endpoint().await, relay.cluster.clone(), peer_areas())
        .expect("a valid rule")
        .with_limits(lingering());

    let guard = step("pull timeout", pulls.pull(Client::Unknown, &bare, &ticket))
        .await
        .expect("pull");
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &bare), &bare, true).await,
        "the pull was announced somewhere other than the name that was asked for",
    );

    drop(guard);
    drop(broadcast);
    publisher.shutdown().await;
}

/// An unwatched pull retires and closes its connection, and the next pull dials anew.
#[tokio::test]
async fn pull_retires_an_unwatched_session() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (publisher, broadcast, ticket) = start_publisher("retired-stream").await;
    let local_name = ticket.to_string();

    let pull_ep = endpoint().await;
    let pull_id = pull_ep.id();
    let pulls = Pulls::new(pull_ep, relay.cluster.clone(), peer_areas())
        .expect("a valid rule")
        .with_limits(lingering());

    let guard = step(
        "pull timeout",
        pulls.pull(Client::Unknown, &local_name, &ticket),
    )
    .await
    .expect("pull");
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &local_name), &local_name, true).await,
        "the pulled broadcast should be announced in the cluster"
    );

    // Nothing wants the pull any more, so it retires and its mirror goes.
    drop(guard);
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &local_name), &local_name, false).await,
        "an unwatched pull should be retired"
    );
    // The relay closes its session with the publisher.
    session_closed(
        &publisher.node,
        pull_id,
        "the relay kept its session with the publisher of a retired pull",
    )
    .await;

    // The same ticket dials a new session.
    let guard = step(
        "re-pull timeout",
        pulls.pull(Client::Unknown, &local_name, &ticket),
    )
    .await
    .expect("re-pull");
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &local_name), &local_name, true).await,
        "pulling a retired ticket should dial the publisher again"
    );

    drop(guard);
    drop(broadcast);
    publisher.shutdown().await;
}

/// A pull outlives its publisher re-publishing the broadcast, while a session holds it.
#[tokio::test]
async fn a_pull_survives_the_publisher_republishing() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (publisher, broadcast, ticket) = start_publisher("republished").await;
    let local_name = ticket.to_string();

    let pulls = Pulls::new(endpoint().await, relay.cluster.clone(), peer_areas())
        .expect("a valid rule")
        .with_limits(lingering());
    let guard = step(
        "pull timeout",
        pulls.pull(Client::Unknown, &local_name, &ticket),
    )
    .await
    .expect("pull");
    assert!(wait_for_broadcast(&pulled(&relay.cluster, &local_name), &local_name, true).await);

    drop(broadcast);
    let again = publish_video(&publisher.node, "republished");

    // The held pull serves the new broadcast, not an orphan of the old one.
    let mut served = false;
    for _ in 0..20 {
        if wait_for_broadcast(&pulled(&relay.cluster, &local_name), &local_name, true).await {
            let mirrored = routed_broadcast(
                &pulled(&relay.cluster, &local_name).origin.consume(),
                local_name.as_str(),
            )
            .await
            .expect("mirrored broadcast");
            let track = mirrored.track("catalog.json").expect("track");
            if let Ok(Ok(_)) =
                tokio::time::timeout(Duration::from_secs(2), track.subscribe(None)).await
            {
                served = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(served, "the pull did not follow the re-published broadcast");

    drop(guard);
    drop(again);
    publisher.shutdown().await;
}

/// A relay link publishes the node's public broadcasts and consumes the relay's.
#[tokio::test]
async fn a_relay_link_publishes_and_consumes() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;

    let (endpoint, node) = relay_node().await;
    let link = attached(&node, &relay).await;

    // Publishing: a browser finds the node's public broadcast at the path
    // that names the node.
    let broadcast = publish_video(&node, "studio");
    let sub_origin = moq_tokio::origin::spawn();
    let _browser = established(
        noq_client()
            .with_subscriber(sub_origin.clone())
            .connect(relay.url()),
    )
    .await;
    let path = live_path(endpoint.id(), "studio");
    let seen = announced_at(&sub_origin, path.as_str()).await;
    first_frame(&seen, "catalog.json").await;

    // Consuming: a browser's broadcast resolves through the relay.
    let pub_origin = moq_tokio::origin::spawn();
    let browser_broadcast = pub_origin
        .route("anon/browser-stream", origin::RouteOptions::default())
        .expect("broadcast");
    let track = browser_broadcast
        .broadcast()
        .create_track("data", timed())
        .expect("track");
    let group = track
        .append_group(moq_net::frame::Frame::new(
            moq_net::Timestamp::ZERO,
            b"from-the-browser".as_ref(),
        ))
        .expect("group");
    group.finish().expect("finish");
    let _browser_publisher = established(
        noq_client()
            .with_publisher(pub_origin.consume())
            .connect(relay.url()),
    )
    .await;

    let subscription = step(
        "subscribe timeout",
        node.subscribe("anon/browser-stream").via(Via::Relays),
    )
    .await
    .expect("subscribe through the relay");
    let frame = first_frame(&subscription.broadcast(), "data").await;
    assert_eq!(&frame.payload[..], b"from-the-browser");
    let serving = subscription.serving_link().expect("a serving link");
    assert_eq!(serving.kind, LinkKind::Relay);
    // Detaching withdraws what the relay taught the route table.
    let mut updates = node.route_table().announced();
    let route = step("the relay's route never reached the table", async {
        loop {
            let update = updates.next().await.expect("origin closed");
            let announce = announcement(&update).0;
            if announce.prefix.as_str() == "anon/browser-stream" {
                return announce.route.clone();
            }
        }
    })
    .await;
    assert!(route.cost().value() >= 10, "{route:?}");
    link.detach().await;
    assert_eq!(link.status().get(), MediaRelayStatus::Detached);
    retracted(&mut updates, "anon/browser-stream").await;

    drop(broadcast);
    node.shutdown().await;
}

/// A protocol of the relay's caller, next to the relay on its router: it closes each connection with [`Greeter::CODE`].
#[derive(Debug, Clone)]
struct Greeter;

impl Greeter {
    const ALPN: &[u8] = b"iroh-live-relay/test/greeter";
    const CODE: u32 = 7;
}

impl iroh::protocol::ProtocolHandler for Greeter {
    async fn accept(&self, connection: iroh::endpoint::Connection) -> Result<(), AcceptError> {
        connection.close(Self::CODE.into(), b"hello");
        Ok(())
    }
}

/// Reports whether `endpoint` reaches the [`Greeter`] on `relay`.
async fn greeted(endpoint: &iroh::Endpoint, relay: iroh::EndpointId) -> bool {
    let Ok(connection) = endpoint.connect(relay, Greeter::ALPN).await else {
        return false;
    };
    matches!(
        connection.closed().await,
        iroh::endpoint::ConnectionError::ApplicationClosed(close)
            if close.error_code == Greeter::CODE.into()
    )
}

/// Aborting an embedded relay's task closes its iroh sessions and refuses new ones, while the caller's router serves on.
#[tokio::test]
async fn an_aborted_relay_stops_serving_iroh_clients() {
    let _ = tracing_subscriber::fmt::try_init();
    let endpoint = endpoint().await;
    let mut config = Config::default();
    config.auth.open = true;
    config.bind = (std::net::Ipv6Addr::UNSPECIFIED, 0).into();
    let relay = Relay::bind(config, endpoint.clone())
        .await
        .expect("a valid relay config")
        .with_signals(false);
    let relay_id = relay.endpoint_id();
    let _router = relay
        .mount(iroh::protocol::Router::builder(endpoint))
        .accept(Greeter::ALPN, Greeter)
        .spawn();
    let cluster = relay.cluster().clone();
    let relay_task = tokio::spawn(relay.run());

    let (client_endpoint, client) = relay_node().await;
    let (path, _cam) = publish_own(&client, "cam");
    let link = connected(&client, MediaRelayConfig::iroh(relay_id)).await;
    routed(&cluster.origin.consume(), &path).await;
    assert!(greeted(&client_endpoint, relay_id).await);

    relay_task.abort();
    assert!(relay_task.await.expect_err("aborted").is_cancelled());
    // The live session closes, and the link's redials are refused.
    let mut status = link.status();
    step("the relay session outlived its relay", async {
        while status.get() == MediaRelayStatus::Connected {
            status.updated().await.expect("link gone");
        }
    })
    .await;
    assert!(!connects_soon(&link).await, "a redial got back in");
    let (_late_endpoint, late) = relay_node().await;
    let late_link = late
        .attach_relay(MediaRelayConfig::iroh(relay_id))
        .expect("attach");
    assert!(!connects_soon(&late_link).await, "a new session got in");
    // The caller's own protocol still answers on the same router.
    assert!(greeted(&client_endpoint, relay_id).await);

    client.shutdown().await;
    late.shutdown().await;
}

/// Reports whether `link` connects within two seconds.
async fn connects_soon(link: &iroh_live_node::MediaRelayLink) -> bool {
    let mut status = link.status();
    tokio::time::timeout(Duration::from_secs(2), async {
        while status.get() != MediaRelayStatus::Connected {
            status.updated().await.expect("link gone");
        }
    })
    .await
    .is_ok()
}

/// Attaches `node` to `relay` and waits for the link to connect.
async fn attached(node: &iroh_live::Node, relay: &TestRelay) -> iroh_live_node::MediaRelayLink {
    connected(node, MediaRelayConfig::iroh(relay.iroh_id)).await
}

/// Attaches `node` to the relay `config` names and waits for the link to connect.
async fn connected(
    node: &iroh_live::Node,
    config: MediaRelayConfig,
) -> iroh_live_node::MediaRelayLink {
    let link = node.attach_relay(config).expect("attach");
    let mut status = link.status();
    step("the relay link never connected", async {
        while status.get() != MediaRelayStatus::Connected {
            status.updated().await.expect("link gone");
        }
    })
    .await;
    link
}

/// Gives a relay's route to a path that a direct route already serves time to arrive.
///
/// Waits until the relay routes `path`, then a moment for the last hop: the
/// node announces only its best route, so the relay's second one cannot be
/// awaited.
async fn relay_route_arrives(relay: &TestRelay, path: &str) {
    routed(&relay.cluster.origin.consume(), path).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// A relay-served subscription carries the relay link's readings to the player.
#[tokio::test]
async fn a_relay_served_subscription_carries_link_samples() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (_publisher_endpoint, publisher) = relay_node().await;
    let _publisher_link = attached(&publisher, &relay).await;
    let _broadcast = publish_video(&publisher, "studio");

    let (_viewer_endpoint, viewer) = relay_node().await;
    let link = attached(&viewer, &relay).await;
    let ticket = PeerArea::default()
        .ticket_for(publisher.id(), "studio")
        .expect("a valid broadcast name");
    let subscription = step(
        "subscribe timeout",
        viewer.subscribe(ticket.path()).via(Via::Relays),
    )
    .await
    .expect("subscribe through the relay");

    // A link serves a path once a reader asks it for a track.
    first_frame(&subscription.broadcast(), "catalog.json").await;

    // The transport: the relay link serves the path, and its monitor has
    // measured the link.
    let serving = step("the relay link never reported a round trip", async {
        loop {
            if let Some(serving) = subscription.serving_link()
                && serving.sample.rtt.is_some()
            {
                return serving;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert_eq!(serving.kind, LinkKind::Relay);
    assert_eq!(serving.id, link.id());
    assert!(serving.sample.min_rtt.is_some(), "{serving:?}");

    // The facade: the player's network signals carry the same readings.
    let player = subscription
        .remote_broadcast()
        .play(PlayerConfig::default())
        .expect("play");
    let network = step("the player never saw the relay link's round trip", async {
        loop {
            if let Some(network) = player.stats().network
                && network.rtt.is_some()
            {
                return network;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(network.min_rtt.is_some(), "{network:?}");

    drop(player);
    viewer.shutdown().await;
    publisher.shutdown().await;
}

/// Only granted publications reach a relay.
#[tokio::test]
async fn a_relay_gets_public_publications_only() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (endpoint, node) = relay_node().await;
    // The relay's own id in the set: a relay forwards to anyone, so it never
    // sees a `Peers` publication, even one that names it.
    let public = node
        .publish_at(live_path(node.id(), "public"))
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _public = counter(public.broadcast(), 0);
    let peers = node
        .publish_at(live_path(node.id(), "peers"))
        .audience(Audience::peers([relay.iroh_id]))
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _peers = counter(peers.broadcast(), 0);

    let sub_origin = moq_tokio::origin::spawn();
    let _browser = established(
        noq_client()
            .with_subscriber(sub_origin.clone())
            .connect(relay.url()),
    )
    .await;

    let _public_link = attached(&node, &relay).await;
    announced_at(&sub_origin, public.path().as_str()).await;
    assert!(
        !routed_soon(&sub_origin, peers.path().as_str()).await,
        "a Peers publication reached the relay"
    );

    node.shutdown().await;
    drop(endpoint);
}

/// Shutting a node down detaches its relay links.
#[tokio::test]
async fn shutdown_detaches_relay_links() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (_endpoint, node) = relay_node().await;
    let link = attached(&node, &relay).await;
    let consume_only = node
        .attach_relay(MediaRelayConfig::iroh(relay.iroh_id).with_mode(MediaRelayMode::PublishOnly))
        .expect("attach");

    link.detach().await;
    // The detached link feeds nothing, so a relay subscribe fails.
    let err = step(
        "a relay subscribe with no consuming relay waited",
        node.subscribe("anything").via(Via::Relays),
    )
    .await
    .expect_err("resolved without a relay");
    assert!(matches!(err, Error::NoRoute { .. }), "{err:#}");

    let mut status = consume_only.status();
    step("shutdown hung", node.shutdown()).await;
    step("a relay link outlived its node's shutdown", async {
        while status.get() != MediaRelayStatus::Detached {
            status.updated().await.expect("link gone");
        }
    })
    .await;
}

/// A subscription moves to the relay when its direct session ends, and reads on.
///
/// moq-lite-07 carries the publisher's identity across the relay, so the relay's
/// route serves the broadcast the subscription holds.
#[tokio::test]
async fn losing_the_direct_session_moves_a_subscription_to_the_relay() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let TestNode {
        node: alice,
        router: _alice_router,
        ..
    } = TestNode::spawn(iroh_live::NodeConfig::default()).await;
    let publication = alice
        .publish_at(live_path(alice.id(), "cam"))
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _writer = counter(publication.broadcast(), 0);
    let _alice_link = attached(&alice, &relay).await;

    let (_bob_endpoint, bob) = relay_node().await;
    let subscription = step(
        "subscribe timeout",
        bob.subscribe(publication.path())
            .from(alice.endpoint().id()),
    )
    .await
    .expect("subscribe");
    let mut reader = subscribed(&subscription.broadcast()).await;
    let _bob_link = attached(&bob, &relay).await;
    relay_route_arrives(&relay, publication.path().as_str()).await;

    subscription
        .session()
        .expect("served directly")
        .close(SessionError::Cancel.into());
    step("the relay serves the subscription", async {
        while subscription.serving_link().map(|link| link.kind) != Some(LinkKind::Relay) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let before = subscription.broadcast();
    step("the subscription reads on", async {
        for _ in 0..3 {
            reader.recv_group().await.expect("read").expect("a group");
        }
    })
    .await;
    assert!(
        !before.is_closed(),
        "the broadcast ended with the direct session"
    );

    bob.shutdown().await;
    alice.shutdown().await;
}

/// Subscribes to the counter track of `broadcast` and reads one group.
async fn subscribed(broadcast: &moq_net::broadcast::Consumer) -> moq_net::track::Subscriber {
    let mut reader = step(
        "track subscribe timeout",
        broadcast.track("data").expect("track").subscribe(
            moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
                moq_net::track::Start::Live {
                    min: Some(Duration::from_secs(5)),
                    max: Some(Duration::from_secs(5)),
                },
            )]),
        ),
    )
    .await
    .expect("track subscribe");
    step("no group", reader.recv_group())
        .await
        .expect("track failed")
        .expect("track ended");
    reader
}

/// Returns the hop iroh-live-node derives for `id`, which anyone can compute.
fn hop_of(id: iroh::EndpointId) -> std::num::NonZeroU64 {
    let bytes: [u8; 8] = id.as_bytes()[..8].try_into().expect("32 bytes");
    let value = u64::from_le_bytes(bytes) & ((1u64 << 53) - 1);
    std::num::NonZeroU64::new(value.max(1)).expect("a valid hop")
}

/// A forgery of Alice's path under her hop never reaches Bob's direct subscription.
///
/// Not even once the direct session goes. The test relay lets anyone publish anywhere.
#[tokio::test]
async fn a_relay_cannot_splice_a_forgery_into_a_direct_subscription() {
    const FORGED: u64 = 1_000_000;

    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let TestNode {
        endpoint: alice_endpoint,
        node: alice,
        router: _alice_router,
    } = TestNode::spawn(iroh_live::NodeConfig::default()).await;
    let publication = alice
        .publish_at(live_path(alice.id(), "cam"))
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _writer = counter(publication.broadcast(), 0);

    // Mallory, a browser-like client, publishes at Alice's path, declaring
    // Alice's hop.
    let (mallory, mallory_driver) =
        origin::Producer::new(origin::Config::new(hop_of(alice_endpoint.id())));
    let _mallory_driver = AbortOnDropHandle::new(tokio::spawn(async move {
        moq_net::clock::run(mallory_driver).await;
    }));
    let forged = mallory
        .route(publication.path().as_str(), origin::RouteOptions::default())
        .expect("forged broadcast");
    let _forger = counter(forged.broadcast(), FORGED);
    let _mallory_session = established(
        noq_client()
            .with_publisher(mallory.consume())
            .connect(relay.url()),
    )
    .await;

    let (_bob_endpoint, bob) = relay_node().await;
    let subscription = step(
        "subscribe timeout",
        bob.subscribe(publication.path())
            .from(alice.endpoint().id()),
    )
    .await
    .expect("subscribe");
    let mut reader = subscribed(&subscription.broadcast()).await;
    let _bob_link = attached(&bob, &relay).await;
    relay_route_arrives(&relay, publication.path().as_str()).await;

    subscription
        .session()
        .expect("served directly")
        .close(SessionError::Cancel.into());
    let read = tokio::time::timeout(TIMEOUT, async {
        loop {
            let Ok(Some(mut group)) = reader.recv_group().await else {
                return;
            };
            if let Ok(Some(frame)) = group.read_frame().await {
                let bytes: [u8; 8] = frame.payload[..].try_into().expect("a u64");
                assert!(
                    u64::from_be_bytes(bytes) < FORGED,
                    "the forged broadcast was spliced into the subscription"
                );
            }
        }
    })
    .await;
    assert!(read.is_ok(), "the subscription outlived its direct session");

    bob.shutdown().await;
    alice.shutdown().await;
}

/// A relay route copying a peer's identity never feeds a subscription over the session.
///
/// Mallory publishes at Alice's path through the relay under Alice's identity
/// at a later epoch, which moq ranks above Alice's own route. Bob's session
/// with Alice still resolves the path, reads only Alice, and ends with the
/// session rather than moving to the relay.
#[tokio::test]
async fn a_session_subscription_never_reads_a_relay_copying_the_identity() {
    const FORGED: u64 = 1_000_000;

    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let TestNode {
        endpoint: alice_endpoint,
        node: alice,
        router: _alice_router,
    } = TestNode::spawn(iroh_live::NodeConfig::default()).await;
    let publication: iroh_live_node::Publication = alice
        .publish_at(live_path(alice.id(), "cam"))
        .audience(Audience::Granted)
        .build()
        .expect("publish");
    let _writer = counter(publication.broadcast(), 0);
    let _alice_link = attached(&alice, &relay).await;
    let path = publication.path().as_str();
    let identity = step("alice's identity", alice.route_table().request(path, None))
        .await
        .expect("alice serves her path")
        .info()
        .identity
        .clone()
        .expect("an identity");

    let mallory = moq_tokio::origin::spawn();
    let forged = mallory
        .route(
            path,
            origin::RouteOptions::default().with_identity(identity, u64::from(u32::MAX)),
        )
        .expect("forged broadcast");
    let _forger = counter(forged.broadcast(), FORGED);
    let _mallory_session = established(
        noq_client_on("moq-lite-07")
            .with_publisher(mallory.consume())
            .connect(relay.url()),
    )
    .await;

    let (_bob_endpoint, bob) = relay_node().await;
    let _bob_link = attached(&bob, &relay).await;
    let session = step("bob dials alice", bob.connect(alice_endpoint.id()))
        .await
        .expect("dial");
    relay_route_arrives(&relay, path).await;
    step("the relay serves the forgery", async {
        loop {
            let served = routed_broadcast(&relay.cluster.origin.consume(), path)
                .await
                .expect("routed");
            let mut reader = subscribed(&served).await;
            if let Ok(Some(mut group)) = reader.recv_group().await
                && let Ok(Some(frame)) = group.read_frame().await
                && u64::from_be_bytes(frame.payload[..].try_into().expect("a u64")) >= FORGED
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    let subscription = step(
        "subscribe timeout",
        bob.subscribe(path)
            .from(alice_endpoint.id())
            .via(Via::Direct),
    )
    .await
    .expect("subscribe");
    let mut reader = subscribed(&subscription.broadcast()).await;
    for _ in 0..5 {
        let mut group = step("no group", reader.recv_group())
            .await
            .expect("track failed")
            .expect("track ended");
        if let Some(frame) = step("no frame", group.read_frame()).await.expect("group") {
            let bytes: [u8; 8] = frame.payload[..].try_into().expect("a u64");
            assert!(
                u64::from_be_bytes(bytes) < FORGED,
                "the session read the forged broadcast"
            );
        }
    }

    session.close(SessionError::Cancel.into());
    step(
        "the subscription ends with its session",
        subscription.closed(),
    )
    .await;
    assert_ne!(
        subscription.serving_link().map(|link| link.kind),
        Some(LinkKind::Relay),
        "the subscription moved to the relay"
    );

    bob.shutdown().await;
    alice.shutdown().await;
}

/// The shipped relay keeps iroh clients to their own paths, browsers to `anon/`.
#[tokio::test]
async fn the_shipped_relay_refuses_forged_paths() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().start().await;
    let sub_origin = moq_tokio::origin::spawn();
    let _viewer = established(
        noq_client()
            .with_subscriber(sub_origin.clone())
            .connect(relay.url()),
    )
    .await;

    let alice = iroh::SecretKey::generate().public();
    let (mallory_endpoint, mallory) = relay_node().await;
    let own = mallory
        .publish_at(
            PeerArea::default()
                .path_for(mallory.id(), "cam")
                .expect("a path"),
        )
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _own = counter(own.broadcast(), 0);
    let forged_path = format!("live/{alice}/cam");
    let room_path = format!("rooms/abc/{alice}/cam");
    let forged = mallory
        .publish_at(forged_path.as_str())
        .build::<moq_net::broadcast::Producer>()
        .expect("publish at alice's path");
    let _forged = counter(forged.broadcast(), 0);
    let room_forged = mallory
        .publish_at(room_path.as_str())
        .build::<moq_net::broadcast::Producer>()
        .expect("publish at alice's room path");
    let _room_forged = counter(room_forged.broadcast(), 0);
    let _link = attached(&mallory, &relay).await;

    // A browser tries the same, and publishes under the anonymous prefix.
    let browser = moq_tokio::origin::spawn();
    let browser_forged = browser
        .route(
            format!("live/{alice}/screen").as_str(),
            origin::RouteOptions::default(),
        )
        .expect("broadcast");
    let browser_own = browser
        .route("anon/browser-stream", origin::RouteOptions::default())
        .expect("broadcast");
    let _browser_session = established(
        noq_client()
            .with_publisher(browser.consume())
            .connect(relay.url()),
    )
    .await;

    announced_at(&sub_origin, own.path().as_str()).await;
    announced_at(&sub_origin, "anon/browser-stream").await;
    for path in [forged_path, room_path, format!("live/{alice}/screen")] {
        assert!(
            !routed_soon(&sub_origin, &path).await,
            "the relay took a broadcast at {path} from someone it does not name"
        );
    }

    // And an iroh node reads through it, over the relay's own acceptor.
    let (_viewer_endpoint, viewer) = relay_node().await;
    let _viewer_link = attached(&viewer, &relay).await;
    let track = browser_own
        .broadcast()
        .create_track("data", timed())
        .expect("track");
    let group = track
        .append_group(moq_net::frame::Frame::new(
            moq_net::Timestamp::ZERO,
            b"from-the-browser".as_ref(),
        ))
        .expect("group");
    group.finish().expect("finish");
    let subscription = step(
        "subscribe timeout",
        viewer.subscribe("anon/browser-stream").via(Via::Relays),
    )
    .await
    .expect("subscribe through the relay");
    let frame = first_frame(&subscription.broadcast(), "data").await;
    assert_eq!(&frame.payload[..], b"from-the-browser");

    drop((browser_forged, browser_own));
    viewer.shutdown().await;
    mallory.shutdown().await;
    drop(mallory_endpoint);
}

/// A browser that dials an iroh publisher's path cannot publish beneath it.
///
/// A grant without a root is rooted at the dialed path, so the browser's
/// `anon` prefix must be reduced to that path, not granted as is.
#[tokio::test]
async fn a_browser_cannot_publish_under_a_dialed_iroh_path() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().start().await;
    let sub_origin = moq_tokio::origin::spawn();
    let _viewer = established(
        noq_client()
            .with_subscriber(sub_origin.clone())
            .connect(relay.url()),
    )
    .await;

    let alice = iroh::SecretKey::generate().public();
    let mut held = Vec::new();
    for dialed in [format!("live/{alice}"), format!("rooms/abc/{alice}")] {
        let browser = moq_tokio::origin::spawn();
        held.push(
            browser
                .route("cam", origin::RouteOptions::default())
                .expect("broadcast"),
        );
        let url = relay.url().join(&dialed).expect("a url");
        // The grant leaves nothing to publish there, so the relay refuses the publisher.
        let Err(refused) = step(
            "connect timeout",
            noq_client()
                .with_publisher(browser.consume())
                .connect(url)
                .into_future(),
        )
        .await
        else {
            panic!("the relay admitted a browser publisher at {dialed}");
        };
        assert!(
            matches!(
                refused,
                moq_tokio::Error::MoqNet(moq_net::Error::Session(SessionError::Unauthorized))
            ),
            "{refused}"
        );
    }
    // A browser at the root still publishes under the anonymous prefix.
    let browser = moq_tokio::origin::spawn();
    held.push(
        browser
            .route("anon/hello", origin::RouteOptions::default())
            .expect("broadcast"),
    );
    let session = established(
        noq_client()
            .with_publisher(browser.consume())
            .connect(relay.url()),
    )
    .await;

    announced_at(&sub_origin, "anon/hello").await;
    for path in [
        format!("live/{alice}/cam"),
        format!("rooms/abc/{alice}/cam"),
    ] {
        assert!(
            !routed_soon(&sub_origin, &path).await,
            "a browser published at {path}"
        );
    }
    drop((session, held));
}

/// Two pulls of one publisher share a session, which closes with the last.
#[tokio::test]
async fn a_publisher_session_outlives_all_but_its_last_pull() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (publisher, first_broadcast, first) = start_publisher("first").await;
    let second_broadcast = publish_video(&publisher.node, "second");
    let second = PeerArea::default()
        .ticket_for(publisher.id(), "second")
        .expect("a valid broadcast name");
    let (first_name, second_name) = (first.to_string(), second.to_string());

    let pull_ep = endpoint().await;
    let pull_id = pull_ep.id();
    let pulls = Pulls::new(pull_ep, relay.cluster.clone(), peer_areas())
        .expect("a valid rule")
        .with_limits(lingering());
    let first_guard = step(
        "pull timeout",
        pulls.pull(Client::Unknown, &first_name, &first),
    )
    .await
    .expect("pull");
    let second_guard = step(
        "pull timeout",
        pulls.pull(Client::Unknown, &second_name, &second),
    )
    .await
    .expect("pull");
    for name in [&first_name, &second_name] {
        assert!(
            wait_for_broadcast(&pulled(&relay.cluster, name), name, true).await,
            "{name} was never mirrored"
        );
    }
    let pull_sessions = || {
        publisher
            .node
            .sessions()
            .get()
            .iter()
            .filter(|session| session.peer() == pull_id)
            .count()
    };
    assert_eq!(
        pull_sessions(),
        1,
        "two pulls of one publisher, two sessions"
    );

    drop(first_guard);
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &first_name), &first_name, false).await,
        "the first pull was not retired"
    );
    let mirrored = routed_broadcast(
        &pulled(&relay.cluster, &second_name).origin.consume(),
        second_name.as_str(),
    )
    .await
    .expect("the second pull's mirror");
    first_frame(&mirrored, "catalog.json").await;
    assert_eq!(
        pull_sessions(),
        1,
        "retiring one pull closed the session the other reads"
    );
    drop(mirrored);

    drop(second_guard);
    session_closed(
        &publisher.node,
        pull_id,
        "the session outlived the last pull",
    )
    .await;

    drop((first_broadcast, second_broadcast));
    publisher.shutdown().await;
}

/// A pull lets none of the publisher's other broadcasts into the cluster, not even while it dials.
#[tokio::test]
async fn a_pull_keeps_the_publishers_other_broadcasts_out() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (publisher, wanted_broadcast, wanted) = start_publisher("wanted").await;
    let other_broadcast = publish_video(&publisher.node, "other");
    let other = live_path(publisher.id(), "other");

    // Every path the cluster announces, from before the dial on.
    let cluster = relay.cluster.origin.consume();
    let mut announced = cluster.announced();
    let pulls = Pulls::new(endpoint().await, relay.cluster.clone(), peer_areas())
        .expect("a valid rule")
        .with_limits(lingering());
    let guard = step(
        "pull timeout",
        pulls.pull(Client::Unknown, &wanted.to_string(), &wanted),
    )
    .await
    .expect("pull");

    let mut seen = Vec::new();
    let mut settle = None;
    loop {
        let deadline = settle.unwrap_or_else(|| tokio::time::Instant::now() + TIMEOUT);
        match tokio::time::timeout_at(deadline, announced.next()).await {
            Ok(Some(event)) => {
                let path = announcement(&event).0.prefix.as_str().to_owned();
                if path == wanted.path().as_str() && settle.is_none() {
                    // Give anything announced alongside it time to arrive.
                    settle = Some(tokio::time::Instant::now() + Duration::from_millis(500));
                }
                seen.push(path);
            }
            Ok(None) => panic!("the cluster closed"),
            Err(_) if settle.is_some() => break,
            Err(_) => panic!("the pulled broadcast was never announced, saw {seen:?}"),
        }
    }
    assert!(
        !seen.contains(&other),
        "the publisher's other broadcast entered the cluster: {seen:?}"
    );

    drop(guard);
    drop((wanted_broadcast, other_broadcast));
    publisher.shutdown().await;
}

/// Waits until `announced` reports `path` present, or absent, collecting every path it reports in `seen`.
///
/// Panics with `what` after [`TIMEOUT`].
async fn wait_for_announcement(
    announced: &mut moq_net::announce::Consumer,
    path: &str,
    present: bool,
    seen: &mut Vec<String>,
    what: &str,
) {
    loop {
        let event = tokio::time::timeout(TIMEOUT, announced.next())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}, saw {seen:?}"))
            .expect("the cluster closed");
        let (announce, is_present) = announcement(&event);
        seen.push(announce.prefix.as_str().to_owned());
        if announce.prefix.as_str() == path && is_present == present {
            return;
        }
    }
}

/// A pull resolves its broadcast again over the session it holds, and still keeps the publisher's other broadcasts out.
///
/// The pull node claims the ticket's path only while a read lives. When the
/// broadcast ends, the claim goes and the session with the publisher narrows,
/// and resolving again widens the same session.
#[tokio::test]
async fn a_pull_resolves_again_over_its_session_and_keeps_other_broadcasts_out() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let (publisher, wanted_broadcast, wanted) = start_publisher("wanted").await;
    let other_broadcast = publish_video(&publisher.node, "other");
    let other = live_path(publisher.id(), "other");
    let (local_name, wanted_path) = (wanted.to_string(), wanted.path().to_string());

    // Every path the cluster announces, from before the dial on.
    let cluster = relay.cluster.origin.consume();
    let mut announced = cluster.announced();
    let mut seen = Vec::new();

    let pull_ep = endpoint().await;
    let pull_id = pull_ep.id();
    let pulls = Pulls::new(pull_ep, relay.cluster.clone(), peer_areas())
        .expect("a valid rule")
        .with_limits(lingering());
    let guard = step(
        "pull timeout",
        pulls.pull(Client::Unknown, &local_name, &wanted),
    )
    .await
    .expect("pull");
    wait_for_announcement(
        &mut announced,
        &wanted_path,
        true,
        &mut seen,
        "the first announcement",
    )
    .await;
    let pull_sessions = || {
        publisher
            .node
            .sessions()
            .get()
            .into_iter()
            .filter(|session| session.peer() == pull_id)
            .collect::<Vec<_>>()
    };
    let session = pull_sessions();
    assert_eq!(session.len(), 1, "one pull, {} sessions", session.len());

    // The broadcast ends, which ends the read and releases its claim.
    drop(wanted_broadcast);
    wait_for_announcement(
        &mut announced,
        &wanted_path,
        false,
        &mut seen,
        "the retraction",
    )
    .await;

    // The publisher serves the path again, and the pull resolves it again.
    let again = publish_video(&publisher.node, "wanted");
    wait_for_announcement(
        &mut announced,
        &wanted_path,
        true,
        &mut seen,
        "the second announcement",
    )
    .await;
    let mirrored = routed_broadcast(
        &pulled(&relay.cluster, &local_name).origin.consume(),
        local_name.as_str(),
    )
    .await
    .expect("the pull's mirror");
    first_frame(&mirrored, "catalog.json").await;
    assert_eq!(
        pull_sessions(),
        session,
        "resolving again replaced the session with the publisher"
    );

    // Give anything announced alongside it time to arrive.
    let settle = tokio::time::Instant::now() + Duration::from_millis(500);
    while let Ok(Some(event)) = tokio::time::timeout_at(settle, announced.next()).await {
        seen.push(announcement(&event).0.prefix.as_str().to_owned());
    }
    assert!(
        !seen.contains(&other),
        "the publisher's other broadcast entered the cluster: {seen:?}"
    );

    drop((guard, mirrored));
    drop((again, other_broadcast));
    publisher.shutdown().await;
}

/// A ticket that names the relay itself pulls nothing.
#[tokio::test]
async fn a_ticket_naming_the_relay_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let pull_ep = endpoint().await;
    let own = PeerArea::default()
        .ticket_for(pull_ep.id(), "own")
        .expect("a valid broadcast name");
    let pulls = Pulls::new(pull_ep, relay.cluster.clone(), peer_areas())
        .expect("a valid rule")
        .with_limits(lingering());
    let err = step(
        "pull timeout",
        pulls.pull(Client::Unknown, &own.to_string(), &own),
    )
    .await
    .expect_err("a pull of the relay's own ticket");
    assert!(
        matches!(err, iroh_live_relay::Error::OwnTicket { .. }),
        "{err:#}"
    );
}

/// A forged room broadcast that a relay routes never reaches the room.
///
/// The room reads each member over its own session, even with the forgery routed first.
#[tokio::test]
async fn a_relay_cannot_forge_a_room_members_broadcast() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let alice = iroh_live::RoomsNode::new(endpoint().await);
    let bob = iroh_live::RoomsNode::new(endpoint().await);
    let room_a = alice
        .rooms
        .join(
            &iroh_live::rooms::RoomTicket::generate(),
            Some("alice".into()),
        )
        .await
        .expect("join");
    let cam_path = room_a
        .path_for(bob.node.id(), "cam")
        .expect("a path")
        .to_string();

    // Mallory publishes Bob's camera into the relay before Bob is there.
    let mallory = moq_tokio::origin::spawn();
    let forged = mallory
        .route(cam_path.as_str(), origin::RouteOptions::default())
        .expect("forged broadcast");
    let mut track = forged
        .broadcast()
        .create_track("data", timed().with_max_age(Duration::from_secs(5)))
        .expect("track");
    let _forger = AbortOnDropHandle::new(tokio::spawn(async move {
        while track
            .write_frame(moq_net::frame::Frame::new(now(), &b"forged"[..]))
            .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }));
    let _mallory_session = established(
        noq_client()
            .with_publisher(mallory.consume())
            .connect(relay.url()),
    )
    .await;

    // Alice consumes through the relay, and the forged route is in her table.
    let link = attached(&alice.node, &relay).await;
    routed(&alice.node.route_table(), cam_path.as_str()).await;

    let room_b = bob
        .rooms
        .join(&room_a.ticket(), Some("bob".into()))
        .await
        .expect("join");
    let cam: iroh_live_node::Publication = room_b
        .publish("cam")
        .expect("joined")
        .build()
        .expect("publish");
    let cam = cam.broadcast().clone();
    let _writer = counter(&cam, 0);
    let subscription = step("subscribe timeout", room_a.subscribe(bob.node.id(), "cam"))
        .await
        .expect("subscribe");
    let frame = first_frame(&subscription.broadcast(), "data").await;
    assert_ne!(
        &frame.payload[..],
        b"forged",
        "the relay's forgery reached the room"
    );

    bob.shutdown().await;
    alice.shutdown().await;
    drop(link);
}

/// Returns the config of `relay` as a trusted media relay, with a token that publishes and reads under `room`.
fn trusted_with_room_token(relay: &TestRelay, keys: &KeySet, room: &str) -> MediaRelayConfig {
    let token = jwt(keys, claims(&[room], &[room]));
    MediaRelayConfig::iroh(relay.iroh_id)
        .with_trusted_prefix(prefix(room))
        .with_token(token.parse().expect("not empty"))
}

/// Binds a node that declares the rooms peer area, as a rooms node does.
async fn room_node() -> (iroh::Endpoint, iroh_live::Node) {
    let endpoint = endpoint().await;
    let areas = PeerAreas::default()
        .with_area(PeerArea::per_group(prefix("rooms")))
        .expect("apart from live");
    let config = iroh_live::NodeConfig::default()
        .with_peer_areas(areas)
        .expect("declares live");
    (endpoint.clone(), iroh_live::Node::new(endpoint, config))
}

/// Room members reach each other through the shipped media relay, each only at its own paths.
///
/// A token for the room lets each holder publish at `rooms/<room>/<its id>/`
/// alone, so a third holder cannot announce at a member's path.
#[tokio::test]
async fn room_members_fan_out_through_a_trusted_relay_at_their_own_paths() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;
    let room = "rooms/abc";
    let (_alice_endpoint, alice) = room_node().await;
    let (_bob_endpoint, bob) = room_node().await;
    let (_mallory_endpoint, mallory) = room_node().await;

    let alice_group = alice.peer_group(room).expect("a peer group");
    alice_group.set_members([bob.id()]);
    let cam: iroh_live_node::Publication = alice_group.publish("cam").build().expect("publish");
    let _writer = counter(cam.broadcast(), 0);
    let _alice_link = alice
        .attach_relay(trusted_with_room_token(&relay, &keys, room))
        .expect("attach");
    routed(&relay.cluster.origin.consume(), cam.path().as_str()).await;

    // Bob never dials Alice, so the relay alone can serve him.
    let bob_group = bob.peer_group(room).expect("a peer group");
    bob_group.set_members([alice.id()]);
    let _bob_link = bob
        .attach_relay(trusted_with_room_token(&relay, &keys, room))
        .expect("attach");
    let cam_path = bob_group.path_for(alice.id(), "cam").expect("a path");
    assert_eq!(cam_path, *cam.path());
    let subscription = step(
        "subscribe timeout",
        bob.subscribe(cam_path).via(Via::Relays),
    )
    .await
    .expect("subscribe through the trusted relay");
    first_frame(&subscription.broadcast(), "data").await;

    // Mallory holds a token for the same room, and publishes at her own path
    // there and at Alice's.
    let own_path = format!("{room}/{}/cam", mallory.id());
    let forged_path = format!("{room}/{}/screen", alice.id());
    let own = mallory
        .publish_at(own_path.as_str())
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _own = counter(own.broadcast(), 0);
    let forged = mallory
        .publish_at(forged_path.as_str())
        .build::<moq_net::broadcast::Producer>()
        .expect("publish at alice's room path");
    let _forged = counter(forged.broadcast(), 0);
    let _mallory_link = mallory
        .attach_relay(trusted_with_room_token(&relay, &keys, room))
        .expect("attach");
    routed(&relay.cluster.origin.consume(), &own_path).await;
    assert!(
        !routed_soon(&relay.cluster.origin, &forged_path).await,
        "the relay took a broadcast at a room member's path from another token holder"
    );

    for node in [alice, bob, mallory] {
        node.shutdown().await;
    }
}

/// A token in an `iroh://` URL's query is presented as the connection credential.
#[tokio::test]
async fn an_iroh_url_presents_the_token_in_its_query() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;

    let (_endpoint, holder) = relay_node().await;
    let granted = holder
        .publish_at("tokens/cam")
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _granted = counter(granted.broadcast(), 0);
    let url = format!(
        "iroh://{}/?jwt={}",
        relay.iroh_id,
        jwt(&keys, claims(&["tokens"], &[""]))
    )
    .parse()
    .expect("a url");
    let _link = holder
        .attach_relay(MediaRelayConfig::new(url))
        .expect("attach");
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;

    holder.shutdown().await;
}

/// With a key, an iroh client's valid token decides what it publishes, and nothing more.
#[tokio::test]
async fn an_iroh_client_with_a_valid_token_publishes_where_it_allows() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;

    let (_endpoint, holder) = relay_node().await;
    let granted = holder
        .publish_at("tokens/cam")
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _granted = counter(granted.broadcast(), 0);
    let own = holder
        .publish_at(
            PeerArea::default()
                .path_for(holder.id(), "cam")
                .expect("a path"),
        )
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _own = counter(own.broadcast(), 0);
    let _link = attach_with_token(
        &holder,
        &relay,
        Some(jwt(&keys, claims(&["tokens"], &[""]))),
    );
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    assert!(
        !routed_soon(&relay.cluster.origin, own.path().as_str()).await,
        "without --auth-own-paths, the token grants only what it states"
    );

    holder.shutdown().await;
}

/// With a key, an iroh client whose token the keys reject is refused, not narrowed.
#[tokio::test]
async fn an_iroh_client_with_a_bad_token_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().keys(&signing_keys()).start().await;
    let (_endpoint, forger) = relay_node().await;
    let own = forger
        .publish_at(
            PeerArea::default()
                .path_for(forger.id(), "cam")
                .expect("a path"),
        )
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _own = counter(own.broadcast(), 0);
    // Signed by a key the relay does not hold.
    let _link = attach_with_token(
        &forger,
        &relay,
        Some(jwt(&signing_keys(), claims(&["tokens"], &[""]))),
    );
    assert!(
        !routed_soon(&relay.cluster.origin, own.path().as_str()).await,
        "a session with a forged token was admitted"
    );
    forger.shutdown().await;
}

/// With a key, a browser's signed token decides what it publishes, and a bad one is refused.
#[tokio::test]
async fn a_browser_with_a_signed_token_publishes_where_it_allows() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;

    let browser = moq_tokio::origin::spawn();
    // Two segments, which the public rule refuses.
    let _cam = browser
        .route("studio/cam", origin::RouteOptions::default())
        .expect("broadcast");
    let mut url = relay.url();
    url.query_pairs_mut()
        .append_pair("jwt", &jwt(&keys, claims(&["studio"], &[""])));
    let _session = established(noq_client().with_publisher(browser.consume()).connect(url)).await;
    routed(&relay.cluster.origin.consume(), "studio/cam").await;

    // A forged token: the session must not publish, even a name the public
    // rule would allow.
    let forger = moq_tokio::origin::spawn();
    let _screen = forger
        .route("anon/screen", origin::RouteOptions::default())
        .expect("broadcast");
    let _studio = forger
        .route("studio/screen", origin::RouteOptions::default())
        .expect("broadcast");
    let mut forged = relay.url();
    forged
        .query_pairs_mut()
        .append_pair("jwt", &jwt(&signing_keys(), claims(&["studio"], &[""])));
    let forged = noq_client()
        .with_publisher(forger.consume())
        .connect(forged);
    // The client's half of the handshake may complete before the refusal.
    // Held, since dropping the connection would close the session.
    let _forged = tokio::time::timeout(TIMEOUT, forged.clone().into_future()).await;
    for path in ["anon/screen", "studio/screen"] {
        assert!(
            !routed_soon(&relay.cluster.origin, path).await,
            "a session with a forged token published {path}"
        );
    }
    drop(browser);
}

/// A client of either transport that publishes `studio/<name>-<transport>` with a JWT, kept while this lives.
struct Studio {
    /// The iroh client's relay link, `None` for a browser.
    link: Option<iroh_live_node::MediaRelayLink>,
    _keep: Box<dyn std::any::Any>,
}

/// Starts a browser and an iroh client that publish `studio/<name>-browser` and `studio/<name>-iroh` with `token`.
async fn studios(relay: &TestRelay, name: &str, token: &str) -> [Studio; 2] {
    let browser = browser_publishing(relay, &format!("studio/{name}-browser"), token).await;
    let (endpoint, node) = relay_node().await;
    let cam = publish_at(&node, &format!("studio/{name}-iroh"));
    let link = attach_with_token(&node, relay, Some(token.to_owned()));
    [
        Studio {
            link: None,
            _keep: browser,
        },
        Studio {
            link: Some(link),
            _keep: Box::new((endpoint, node, cam)),
        },
    ]
}

/// Returns the paths [`studios`] publishes at for `name`.
fn studio_paths(name: &str) -> [String; 2] {
    [
        format!("studio/{name}-browser"),
        format!("studio/{name}-iroh"),
    ]
}

/// Waits until `relay` no longer routes `path`.
async fn gone(relay: &TestRelay, path: &str) {
    step(&format!("{path} leaves the relay"), async {
        while routed_soon(&relay.cluster.origin, path).await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
}

/// Returns a key set of one fresh key with a key id, which a set selects keys by.
fn keyed() -> KeySet {
    let key = Key::generate(Algorithm::HS256, Some(moq_auth::KeyId::random())).expect("a key");
    KeySet::new([Arc::new(key)]).expect("distinct key ids")
}

/// Returns a set of the keys of `sets`.
fn joined(sets: &[&KeySet]) -> KeySet {
    KeySet::new(sets.iter().flat_map(|set| set.keys().iter().cloned())).expect("distinct key ids")
}

/// Browsers and iroh clients see each change of the key file alike, new sessions and live ones.
///
/// Covers a rewrite with the same key, rotation to a set, an unparsable file
/// (new tokens refused as unavailable, live sessions kept), removal (every
/// session ends), restore, and rotation away from a key.
#[tokio::test]
async fn the_key_file_decides_both_transports_alike() {
    let _ = tracing_subscriber::fmt::try_init();
    const FILE_CHECK: Duration = Duration::from_millis(1500);
    let token = |keys: &KeySet| jwt(keys, claims(&["studio"], &[""]));
    let first = keyed();
    let file = NamedTempFile::new().expect("a temp file");
    first.keys()[0]
        .to_file(file.path())
        .expect("writes a single JWK");
    let mut config = Config::default();
    config.auth.key = Some(file.path().to_owned());
    config.auth.public_subscribe = vec![prefix("public")];
    let relay = TestRelay::with_config(config).start().await;
    let origin = || relay.cluster.origin.consume();
    let live = studios(&relay, "live", &token(&first)).await;
    for path in studio_paths("live") {
        routed(&origin(), &path).await;
    }

    // The same key written as a set keeps the live sessions.
    first.to_file(file.path()).expect("writes the set");
    tokio::time::sleep(FILE_CHECK + Duration::from_secs(1)).await;
    let live_link = live[1].link.as_ref().expect("an iroh client");
    assert_eq!(live_link.status().get(), MediaRelayStatus::Connected);

    // The natural rotation: a set with the old key and a new one.
    let second = keyed();
    joined(&[&first, &second])
        .to_file(file.path())
        .expect("writes the set");
    tokio::time::sleep(FILE_CHECK).await;
    let _set = studios(&relay, "set", &token(&second)).await;
    for path in studio_paths("set").iter().chain(&studio_paths("live")) {
        routed(&origin(), path).await;
    }

    // Emptied, as a rewrite in place leaves it for a moment.
    std::fs::write(file.path(), "").expect("empties the file");
    tokio::time::sleep(FILE_CHECK).await;
    let stale = studios(&relay, "stale", &token(&first)).await;
    let stale_link = stale[1].link.as_ref().expect("an iroh client");
    let stale_statuses = record_statuses(stale_link);
    status_becomes(stale_link, MediaRelayStatus::Reconnecting).await;
    for path in studio_paths("stale") {
        assert!(!routed_soon(&relay.cluster.origin, &path).await, "{path}");
    }
    // A decision made again meanwhile keeps the live sessions.
    relay.access().reauthorize_all();
    for path in studio_paths("live") {
        assert!(routed_soon(&relay.cluster.origin, &path).await, "{path}");
    }

    // Removed: the live sessions end, and the iroh client's link redials.
    std::fs::remove_file(file.path()).expect("removes the file");
    for path in studio_paths("live") {
        gone(&relay, &path).await;
    }
    status_becomes(live_link, MediaRelayStatus::Reconnecting).await;
    let _gone = browser_publishing(&relay, "studio/gone", &token(&first)).await;
    assert!(!routed_soon(&relay.cluster.origin, "studio/gone").await);

    // Back: the waiting iroh client gets in, never having been refused.
    first.to_file(file.path()).expect("writes the set");
    routed(&origin(), "studio/stale-iroh").await;
    let seen = stale_statuses.seen();
    assert!(
        !seen
            .iter()
            .any(|status| matches!(status, MediaRelayStatus::Refused(_))),
        "a key file the relay could not use looked like a refusal: {seen:?}"
    );

    // Rotated away from the key: its live sessions end, a public reader
    // stays, and the new key admits.
    let after = studios(&relay, "after", &token(&first)).await;
    for path in studio_paths("after") {
        routed(&origin(), &path).await;
    }
    let public = browser_at(&relay, "", None)
        .await
        .expect("the public area admits a browser without a token");
    let rotated = keyed();
    rotated.to_file(file.path()).expect("writes the set");
    for path in studio_paths("after") {
        gone(&relay, &path).await;
    }
    assert!(
        tokio::time::timeout(FILE_CHECK, public.closed())
            .await
            .is_err(),
        "the public reader was closed"
    );
    let after_link = after[1].link.as_ref().expect("an iroh client");
    status_becomes(after_link, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;
    let _new = studios(&relay, "new", &token(&rotated)).await;
    for path in studio_paths("new") {
        routed(&origin(), &path).await;
    }
}

/// With a key, an iroh client's session closes when its token expires, and its broadcast leaves.
#[tokio::test]
async fn an_iroh_clients_session_closes_when_its_token_expires() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;
    let token = jwt(
        &keys,
        expiring_at(
            claims(&["tokens"], &[""]),
            SystemTime::now() + Duration::from_secs(5),
        ),
    );

    let (_endpoint, holder) = relay_node().await;
    let cam = holder
        .publish_at("tokens/cam")
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _cam = counter(cam.broadcast(), 0);
    let mut updates = relay.cluster.origin.consume().announced();
    let link = attach_with_token(&holder, &relay, Some(token));
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    // The redial presents the same expired token, which the relay refuses.
    retracted(&mut updates, "tokens/cam").await;
    assert!(!routed_soon(&relay.cluster.origin, "tokens/cam").await);
    status_becomes(&link, MediaRelayStatus::Refused(Refusal::Expired)).await;

    holder.shutdown().await;
}

/// An iroh relay link presents the tokens set on it.
///
/// At the first token's expiry the relay sends a GOAWAY, and the link moves to
/// a session with the fresh token before the drained one is cut, so it never
/// reports a drop or a refusal.
#[tokio::test]
async fn a_relay_link_presents_a_fresh_token_when_it_redials() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped()
        .keys(&keys)
        .drain_timeout(DRAIN)
        .start()
        .await;

    let (_endpoint, holder) = relay_node().await;
    let cam = holder
        .publish_at("tokens/cam")
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _cam = counter(cam.broadcast(), 0);
    // The first token expires, so the relay drains the session.
    let lifetime = Duration::from_secs(3);
    let expired = tokio::time::Instant::now() + lifetime;
    let first = jwt(
        &keys,
        expiring_at(claims(&["tokens"], &[""]), SystemTime::now() + lifetime),
    );
    let link = attach_with_token(&holder, &relay, Some(first));
    let statuses = record_statuses(&link);
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    let fresh = jwt(&keys, claims(&["tokens"], &[""]))
        .parse()
        .expect("not empty");
    link.tokens().set(vec![fresh]);

    // Past the drained session's deadline: a link that stayed would have been
    // cut, and one that redialed with the first token refused.
    tokio::time::sleep_until(expired + DRAIN + Duration::from_secs(1)).await;
    moved_without_a_drop(&relay, &link, &statuses).await;

    holder.shutdown().await;
}

/// How long the token tests' relay lets a session run after its GOAWAY.
///
/// Longer than the link's first redial pause, so a young session moves before its cut.
const DRAIN: Duration = Duration::from_secs(3);

/// Asserts that `link` still serves `tokens/cam` through `relay`, and never dropped or was refused.
async fn moved_without_a_drop(
    relay: &TestRelay,
    link: &iroh_live_node::MediaRelayLink,
    statuses: &Statuses,
) {
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    assert_eq!(link.status().get(), MediaRelayStatus::Connected);
    let seen = statuses.seen();
    assert!(
        seen.iter().all(|status| matches!(
            status,
            MediaRelayStatus::Connecting | MediaRelayStatus::Connected
        )),
        "the link dropped or was refused on its GOAWAY: {seen:?}"
    );
}

/// A relay link that publishes outside its token's grant keeps its session.
///
/// moq-lite-07 closes a dialed session over a publication outside the grant
/// when it is served from a local handle. The node serves the relay through an
/// upstream one, so moq leaves the stray publication off and the link stays.
#[tokio::test]
async fn a_relay_link_keeps_its_session_when_the_node_publishes_outside_its_grant() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;

    let (_endpoint, holder) = relay_node().await;
    let _cam = publish_at(&holder, "tokens/cam");
    let _stray = publish_at(&holder, "other/cam");
    let link = attach_with_token(
        &holder,
        &relay,
        Some(jwt(&keys, claims(&["tokens"], &[""]))),
    );
    status_becomes(&link, MediaRelayStatus::Connected).await;
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    assert!(
        !routed_soon(&relay.cluster.origin, "other/cam").await,
        "the relay took a publication outside the token's grant"
    );

    // A stray publication while the session runs leaves it up, too.
    let mut status = link.status();
    let _late_stray = publish_at(&holder, "other/late");
    let _late = publish_at(&holder, "tokens/late");
    routed(&relay.cluster.origin.consume(), "tokens/late").await;
    assert!(
        !routed_soon(&relay.cluster.origin, "other/late").await,
        "the relay took a publication outside the token's grant"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), status.updated())
            .await
            .is_err(),
        "the relay link changed status: {:?}",
        status.get()
    );
    assert_eq!(status.get(), MediaRelayStatus::Connected);

    holder.shutdown().await;
}

/// An iroh relay link that renewed its token before the old one expired moves to a new session, and reports no refusal.
///
/// At the old token's expiry the relay asks the client to reconnect, as at
/// `--max-session`, and the client dials with the token set on it now.
#[tokio::test]
async fn a_renewed_token_moves_an_iroh_link_without_a_refusal() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;
    let (_endpoint, holder) = relay_node().await;
    let _cam = publish_at(&holder, "tokens/cam");
    let first = jwt(
        &keys,
        expiring_at(
            claims(&["tokens"], &[""]),
            SystemTime::now() + Duration::from_secs(3),
        ),
    );
    let link = attach_with_token(&holder, &relay, Some(first));
    let statuses = record_statuses(&link);
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    let fresh = jwt(&keys, claims(&["tokens"], &[""]))
        .parse()
        .expect("not empty");
    link.tokens().set(vec![fresh]);
    // Past the first token's expiry and the drain after it.
    tokio::time::sleep(Duration::from_secs(10)).await;
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    status_becomes(&link, MediaRelayStatus::Connected).await;
    let seen = statuses.seen();
    assert!(
        !seen
            .iter()
            .any(|status| matches!(status, MediaRelayStatus::Refused(_))),
        "a renewed token's link reported a refusal: {seen:?}"
    );
    holder.shutdown().await;
}

/// An iroh relay link to a relay that is down at attach keeps redialing until the relay is up.
#[tokio::test]
async fn a_relay_link_waits_for_a_relay_that_is_down_at_attach() {
    let _ = tracing_subscriber::fmt::try_init();
    let secret_key = iroh::SecretKey::generate();
    let (_endpoint, holder) = relay_node().await;
    let cam = holder
        .publish_at(
            PeerArea::default()
                .path_for(holder.id(), "cam")
                .expect("a path"),
        )
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let _cam = counter(cam.broadcast(), 0);
    let link = holder
        .attach_relay(MediaRelayConfig::iroh(secret_key.public()))
        .expect("attach");
    let mut status = link.status();
    step("the first dial fails", async {
        while status.get() != MediaRelayStatus::Reconnecting {
            status.updated().await.expect("link gone");
        }
    })
    .await;

    let relay = TestRelay::shipped().secret_key(secret_key).start().await;
    step("the relay link connects once the relay is up", async {
        while status.get() != MediaRelayStatus::Connected {
            status.updated().await.expect("link gone");
        }
    })
    .await;
    routed(&relay.cluster.origin.consume(), cam.path().as_str()).await;

    holder.shutdown().await;
}

/// A private relay without a public area refuses sessions without a token, own paths included.
///
/// An iroh client's relay link reports the refusal.
#[tokio::test]
async fn a_private_relay_refuses_sessions_without_a_token() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().keys(&signing_keys()).start().await;

    let browser = moq_tokio::origin::spawn();
    let _screen = browser
        .route("anon/screen", origin::RouteOptions::default())
        .expect("broadcast");
    let connection = noq_client()
        .with_publisher(browser.consume())
        .connect(relay.url());
    // The client's half of the handshake may complete before the refusal.
    // Held, since dropping the connection would close the session.
    let _session = tokio::time::timeout(TIMEOUT, connection.into_future()).await;
    assert!(!routed_soon(&relay.cluster.origin, "anon/screen").await);

    let (_endpoint, client) = relay_node().await;
    let (own, _own) = publish_own(&client, "cam");
    let link = attach_with_token(&client, &relay, None);
    status_becomes(&link, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;
    assert!(!routed_soon(&relay.cluster.origin, &own).await);
    client.shutdown().await;
}

/// Dials `relay` as a browser at the ticket `name`, with `token` if set, and holds the connection.
///
/// The client's half of the handshake may complete before a refusal, so this
/// does not tell an admitted session from a refused one. `None` if the
/// handshake failed or timed out.
async fn browser_at(
    relay: &TestRelay,
    name: &str,
    token: Option<&str>,
) -> Option<moq_tokio::Connection> {
    let mut url = relay.url();
    url.set_path(name);
    if let Some(token) = token {
        url.query_pairs_mut().append_pair("jwt", token);
    }
    let connection = noq_client()
        .with_subscriber(moq_tokio::origin::spawn())
        .connect(url);
    tokio::time::timeout(TIMEOUT, connection.into_future())
        .await
        .ok()
        .and_then(Result::ok)
}

/// With `--auth-open-pulls` and a key, a browser pulls a ticket only with a token that reads the ticket's path.
#[tokio::test]
async fn a_browser_pulls_under_a_key_only_with_a_token_for_the_path() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("guarded").await;
    let name = ticket.to_string();
    let path = ticket.path().to_string();

    let _anonymous = browser_at(&relay, &name, None).await;
    let _elsewhere = browser_at(&relay, &name, Some(&jwt(&keys, claims(&[], &["other"])))).await;
    let _forged = browser_at(
        &relay,
        &name,
        Some(&jwt(&signing_keys(), claims(&[], &["live"]))),
    )
    .await;
    assert!(
        !routed_soon(&relay.cluster.origin, &path).await,
        "the relay pulled for a session without a token for the path"
    );

    // A token for `live` reaches the ticket's path, though not the name dialed.
    let _reader = browser_at(&relay, &name, Some(&jwt(&keys, claims(&[], &["live"])))).await;
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, true).await,
        "the relay did not pull for a token holder"
    );

    drop(broadcast);
    publisher.shutdown().await;
}

/// Without a key, an iroh client pulls nothing, whatever token it presents.
///
/// The relay's own policy admits the session and ignores the token, so the
/// token must not count as one that grants the pull.
#[tokio::test]
async fn an_iroh_client_pulls_nothing_from_a_relay_without_a_key() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().start().await;
    let (publisher, broadcast, ticket) = start_publisher("guarded").await;
    let name = ticket.to_string();

    let (_endpoint, client) = relay_node().await;
    let url = format!("iroh://{}/{name}?jwt=anything", relay.iroh_id)
        .parse()
        .expect("a valid URL");
    let _link = client
        .attach_relay(MediaRelayConfig::new(url))
        .expect("attach");
    assert!(
        !routed_soon(&relay.cluster.origin, ticket.path().as_str()).await,
        "the relay pulled for an unverified token"
    );

    client.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// Returns a capability that reads everything on the relay, as a membership does.
fn membership() -> MoqCapability {
    MoqCapability::new().with_subscribe(moq_net::Prefix::all())
}

/// Returns a chain from `principal` through a fresh account key to `device`, carrying `capability`.
///
/// The device link expires `ttl` from now, the account's link in an hour.
fn delegated_chain(
    principal: &iroh::SecretKey,
    device: iroh::EndpointId,
    capability: MoqCapability,
    ttl: Duration,
) -> String {
    let account = iroh::SecretKey::generate();
    let now = SystemTime::now();
    Chain::issue(
        principal.as_signing_key(),
        account.public().as_verifying_key(),
        &capability,
        now + Duration::from_secs(3600),
    )
    .delegate(
        account.as_signing_key(),
        device.as_verifying_key(),
        None,
        now + ttl,
    )
    .expect("the account holds the chain")
    .to_token()
}

/// Publishes a counter at `node`'s own path `live/<id>/<name>` and returns the path.
fn publish_own(node: &iroh_live::Node, name: &str) -> (String, Box<dyn std::any::Any>) {
    let publication = node
        .publish_at(
            PeerArea::default()
                .path_for(node.id(), name)
                .expect("a path"),
        )
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let path = publication.path().to_string();
    let counter = counter(publication.broadcast(), 0);
    (path, Box::new((publication, counter)))
}

/// Reports whether `node` subscribes to `path` through its relays within two seconds, for a read that must fail.
async fn reads_soon(node: &iroh_live::Node, path: &str) -> bool {
    reads_within(node, path, Duration::from_secs(2)).await
}

/// Reports whether `node` reads `path` through its media relay within [`TIMEOUT`], for a read that must succeed.
async fn reads(node: &iroh_live::Node, path: &str) -> bool {
    reads_within(node, path, TIMEOUT).await
}

/// Reports whether `node` reads `path` through its media relay within `limit`.
async fn reads_within(node: &iroh_live::Node, path: &str, limit: Duration) -> bool {
    tokio::time::timeout(limit, node.subscribe(path).via(Via::Relays))
        .await
        .is_ok_and(|subscription| subscription.is_ok())
}

/// A private relay with a public area gives sessions without a token exactly that area.
#[tokio::test]
async fn a_public_area_serves_sessions_without_a_token() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::with_config(public_area())
        .keys(&signing_keys())
        .start()
        .await;

    let (_publisher_endpoint, publisher) = relay_node().await;
    let _stage = publish_at(&publisher, "demo/stage");
    let (own, _own) = publish_own(&publisher, "cam");
    let _publisher_link = connected(&publisher, MediaRelayConfig::iroh(relay.iroh_id)).await;
    routed(&relay.cluster.origin.consume(), "demo/stage").await;
    assert!(
        !routed_soon(&relay.cluster.origin, &own).await,
        "a client without a token published at its own path"
    );

    // A browser without a token publishes in the area only, and reads it.
    let browser = moq_tokio::origin::spawn();
    let _area = browser
        .route("demo/browser", origin::RouteOptions::default())
        .expect("broadcast");
    let _outside = browser
        .route("anon/screen", origin::RouteOptions::default())
        .expect("broadcast");
    let reader = moq_tokio::origin::spawn();
    let _session = established(
        noq_client()
            .with_publisher(browser.consume())
            .with_subscriber(reader.clone())
            .connect(relay.url()),
    )
    .await;
    routed(&relay.cluster.origin.consume(), "demo/browser").await;
    assert!(!routed_soon(&relay.cluster.origin, "anon/screen").await);
    announced_at(&reader, "demo/stage").await;

    // An iroh reader without a token reads the area and nothing else.
    let (_reader_endpoint, viewer) = relay_node().await;
    let _viewer_link = connected(&viewer, MediaRelayConfig::iroh(relay.iroh_id)).await;
    assert!(reads(&viewer, "demo/stage").await);
    assert!(!reads_soon(&viewer, &own).await);

    publisher.shutdown().await;
    viewer.shutdown().await;
}

/// `--auth-own-paths everyone` lets an iroh client without a token publish at its own paths, and read nothing more.
#[tokio::test]
async fn public_own_paths_admit_publishing_and_no_reads() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let mut config = Config::default();
    config.auth.own_paths = OwnPathsFor::Everyone;
    let relay = TestRelay::with_config(config).keys(&keys).start().await;

    let (_endpoint, client) = relay_node().await;
    let (own, _own) = publish_own(&client, "cam");
    let _elsewhere = publish_at(&client, "demo/cam");
    let _link = connected(&client, MediaRelayConfig::iroh(relay.iroh_id)).await;
    routed(&relay.cluster.origin.consume(), &own).await;
    assert!(!routed_soon(&relay.cluster.origin, "demo/cam").await);

    // A token holder's broadcast stays out of the anonymous client's reach.
    let (_holder_endpoint, holder) = relay_node().await;
    let _held = publish_at(&holder, "tokens/cam");
    let _holder_link = attach_with_token(
        &holder,
        &relay,
        Some(jwt(&keys, claims(&["tokens"], &[""]))),
    );
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    assert!(!reads_soon(&client, "tokens/cam").await);

    client.shutdown().await;
    holder.shutdown().await;
}

/// A token that never expires is refused unless the relay allows it, for iroh clients and browsers.
#[tokio::test]
async fn a_token_that_never_expires_is_refused_unless_allowed() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let forever = jwt(&keys, claims(&["tokens"], &[""]).with_expires(None));
    for allowed in [false, true] {
        let mut config = Config::default();
        if allowed {
            config.auth.max_token_lifetime = Duration::MAX;
        }
        let relay = TestRelay::with_config(config).keys(&keys).start().await;
        let (_endpoint, client) = relay_node().await;
        let _cam = publish_at(&client, "tokens/cam");
        let _link = attach_with_token(&client, &relay, Some(forever.clone()));
        assert_eq!(
            routed_soon(&relay.cluster.origin, "tokens/cam").await,
            allowed,
            "an iroh client with --max-token-lifetime never: {allowed}"
        );

        let browser = moq_tokio::origin::spawn();
        let _screen = browser
            .route("tokens/screen", origin::RouteOptions::default())
            .expect("broadcast");
        let mut url = relay.url();
        url.query_pairs_mut().append_pair("jwt", &forever);
        let connection = noq_client().with_publisher(browser.consume()).connect(url);
        let _session = tokio::time::timeout(TIMEOUT, connection.into_future()).await;
        assert_eq!(
            routed_soon(&relay.cluster.origin, "tokens/screen").await,
            allowed,
            "a browser with --max-token-lifetime never: {allowed}"
        );
        client.shutdown().await;
    }
}

/// A device with a delegated chain pushes at its own path and reads another member's broadcast.
///
/// This is also the end-to-end test of an `rcan2:` token on a relay link.
#[tokio::test]
async fn a_delegated_chain_admits_an_iroh_client_to_a_private_relay() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .start()
        .await;

    let (_camera_endpoint, camera) = relay_node().await;
    let (own, _own) = publish_own(&camera, "cam");
    let capability = membership().with_publish(prefix(&format!("live/{}", camera.id())));
    let chain = delegated_chain(&team, camera.id(), capability, Duration::from_secs(600));
    let _camera_link = attach_with_token(&camera, &relay, Some(chain));
    routed(&relay.cluster.origin.consume(), &own).await;

    let (_viewer_endpoint, viewer) = relay_node().await;
    let chain = delegated_chain(&team, viewer.id(), membership(), Duration::from_secs(600));
    let _viewer_link = attach_with_token(&viewer, &relay, Some(chain));
    assert!(reads(&viewer, &own).await, "a member could not read");

    camera.shutdown().await;
    viewer.shutdown().await;
}

/// A relay with a key file and a principal admits an iroh client with either kind of token.
#[tokio::test]
async fn a_relay_with_a_key_and_a_principal_takes_either() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .keys(&keys)
        .start()
        .await;

    let (_jwt_endpoint, jwt_holder) = relay_node().await;
    let _jwt_cam = publish_at(&jwt_holder, "tokens/jwt");
    let _jwt_link = attach_with_token(
        &jwt_holder,
        &relay,
        Some(jwt(&keys, claims(&["tokens"], &[""]))),
    );
    routed(&relay.cluster.origin.consume(), "tokens/jwt").await;

    let (_chain_endpoint, chain_holder) = relay_node().await;
    let _chain_cam = publish_at(&chain_holder, "tokens/chain");
    let capability = MoqCapability::new().with_publish(prefix("tokens"));
    let chain = delegated_chain(
        &team,
        chain_holder.id(),
        capability,
        Duration::from_secs(600),
    );
    let _chain_link = attach_with_token(&chain_holder, &relay, Some(chain));
    routed(&relay.cluster.origin.consume(), "tokens/chain").await;

    chain_holder.shutdown().await;
}

/// On a private relay, a token for `live` publishes there only at the holder's spot, and nothing under `rooms/`.
///
/// A chain and a JWT that publish `live` publish at the holder's spot, never
/// at another publisher's, so a viewer of that publisher's ticket never
/// reads a forgery. A browser has no spot, so its JWT publishes nothing there.
#[tokio::test]
async fn a_token_for_the_live_area_publishes_only_at_the_holders_spot() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .keys(&keys)
        .start()
        .await;
    let victim = iroh::SecretKey::generate().public();
    let (_chain_endpoint, chain_holder) = relay_node().await;
    let chain = delegated_chain(
        &team,
        chain_holder.id(),
        membership().with_publish(prefix("live")),
        Duration::from_secs(600),
    );
    let (_jwt_endpoint, jwt_holder) = relay_node().await;
    for (name, holder, token) in [
        ("chain", &chain_holder, chain),
        ("jwt", &jwt_holder, jwt(&keys, claims(&["live"], &[""]))),
    ] {
        let (own, _own) = publish_own(holder, name);
        let own_room = format!("rooms/abc/{}/{name}", holder.id());
        let _own_room = publish_at(holder, &own_room);
        let forged = live_path(victim, name);
        let forged_room = format!("rooms/abc/{victim}/{name}");
        let _forged = publish_at(holder, &forged);
        let _forged_room = publish_at(holder, &forged_room);
        let _link = attach_with_token(holder, &relay, Some(token));
        routed(&relay.cluster.origin.consume(), &own).await;
        // A grant of `live` names no room, so not even its own room path.
        for path in [forged, forged_room, own_room] {
            assert!(
                !routed_soon(&relay.cluster.origin, &path).await,
                "a {name} holder published at {path}"
            );
        }
        holder.shutdown().await;
    }

    let forged = live_path(victim, "browser");
    let _browser = browser_publishing(&relay, &forged, &jwt(&keys, claims(&["live"], &[""]))).await;
    assert!(
        !routed_soon(&relay.cluster.origin, &forged).await,
        "a browser's JWT published at an iroh publisher's path"
    );
}

/// A token that publishes every path reaches above the peer areas, so the relay refuses its session.
///
/// The relay never cuts such a grant down to a spot. This holds for a
/// chain, an iroh client's JWT, a ticket's session and a browser that dials
/// the relay's root alike, even where the rest of the grant lies outside the
/// peer areas. A browser's grant roots at the path it dials, so the same JWT
/// at `/demo` grants `demo` alone and is admitted.
#[tokio::test]
async fn a_token_for_every_path_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .keys(&keys)
        .open_pulls()
        .start()
        .await;
    let (publisher, broadcast, ticket) = start_publisher("refused").await;
    let everything = || jwt(&keys, claims(&[""], &[""]));
    let (_chain_endpoint, chain_holder) = relay_node().await;
    let chain = delegated_chain(
        &team,
        chain_holder.id(),
        MoqCapability::all(),
        Duration::from_secs(600),
    );
    let (_jwt_endpoint, jwt_holder) = relay_node().await;
    let (_ticket_endpoint, ticket_holder) = relay_node().await;
    for (name, holder, token) in [
        ("chain", &chain_holder, chain),
        ("jwt", &jwt_holder, everything()),
        ("ticket", &ticket_holder, everything()),
    ] {
        let (own, _own) = publish_own(holder, name);
        let outside = format!("tokens/{name}");
        let _outside = publish_at(holder, &outside);
        let link = if name == "ticket" {
            attach_at_ticket(holder, &relay, &ticket.to_string(), Some(token))
        } else {
            attach_with_token(holder, &relay, Some(token))
        };
        status_becomes(&link, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;
        for path in [own, outside] {
            assert!(
                !routed_soon(&relay.cluster.origin, &path).await,
                "a {name} session publishing every path was admitted at {path}"
            );
        }
        holder.shutdown().await;
    }

    let _browser = browser_publishing(&relay, "tokens/browser", &everything()).await;
    assert!(
        !routed_soon(&relay.cluster.origin, "tokens/browser").await,
        "a browser's JWT for every path was admitted"
    );
    let _demo = browser_publishing_at(&relay, "demo", &["browser"], &everything()).await;
    routed(&relay.cluster.origin.consume(), "demo/browser").await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A token in a peer area declared with `--peer-area` publishes there only at the holder's spot, and one above it is refused.
///
/// A JWT for the area's root keeps the holder's spot and never another
/// publisher's, and a browser, which has no spot, publishes nothing there
/// while its session publishes beside the area. A JWT for a prefix above the
/// area is refused, its part beside the area too.
#[tokio::test]
async fn a_token_in_a_declared_peer_area_keeps_the_spot_and_one_above_it_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let studio: PeerArea = "studio/a/{peer}".parse().expect("a peer area");
    let mut config = Config::default();
    config.auth.peer_areas = vec![studio.clone()];
    let relay = TestRelay::with_config(config).keys(&keys).start().await;
    let victim = iroh::SecretKey::generate().public();
    let spot = |peer, name| studio.path_for(peer, name).expect("a path").to_string();
    let origin = &relay.cluster.origin;

    let (_endpoint, holder) = relay_node().await;
    let (own, forged) = (spot(holder.id(), "cam"), spot(victim, "cam"));
    let _own = publish_at(&holder, &own);
    let _forged = publish_at(&holder, &forged);
    let token = jwt(&keys, claims(&["studio/a"], &[""]));
    let _link = attach_with_token(&holder, &relay, Some(token.clone()));
    routed(&origin.consume(), &own).await;
    assert!(
        !routed_soon(origin, &forged).await,
        "a token for the area published at another peer's spot"
    );
    holder.shutdown().await;

    let (browser, outside) = (spot(victim, "browser"), "browsers/a".to_owned());
    let with_outside = jwt(&keys, claims(&["studio/a", "browsers"], &[""]));
    let _browser = browser_publishing_each(&relay, &[&browser, &outside], &with_outside).await;
    routed(&origin.consume(), &outside).await;
    assert!(
        !routed_soon(origin, &browser).await,
        "a browser's JWT published in the declared peer area"
    );

    let (_endpoint, holder) = relay_node().await;
    let (own, beside) = (spot(holder.id(), "cam"), "studio/main".to_owned());
    let _own = publish_at(&holder, &own);
    let _beside = publish_at(&holder, &beside);
    let above = jwt(&keys, claims(&["studio"], &[""]));
    let link = attach_with_token(&holder, &relay, Some(above));
    status_becomes(&link, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;
    for path in [own, beside] {
        assert!(
            !routed_soon(origin, &path).await,
            "a token above the declared peer area was admitted at {path}"
        );
    }
    holder.shutdown().await;
}

/// Returns the config of a private relay that takes a custom iroh policy, where clients publish at their own paths.
fn for_a_custom_policy() -> Config {
    let mut config = Config::default();
    config.auth.own_paths = OwnPathsFor::Everyone;
    config.auth.public_subscribe = vec!["demo".parse().expect("a prefix")];
    config
}

/// A custom iroh policy decides the live sessions again when it changes, or on `reauthorize_all`.
#[tokio::test]
async fn a_custom_iroh_policy_closes_the_sessions_it_refuses() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::with_config(for_a_custom_policy()).start().await;
    let (_alice_endpoint, alice) = relay_node().await;
    let (_bob_endpoint, bob) = relay_node().await;
    let contacts = Arc::new(std::sync::RwLock::new(BTreeSet::from([
        alice.id(),
        bob.id(),
    ])));
    let allowed = contacts.clone();
    let access = relay.access();
    access
        .set_iroh_policy(
            access
                .default_iroh_policy()
                .filter(move |request| allowed.read().expect("poisoned").contains(request.peer())),
        )
        .expect("a private relay");

    let mut updates = relay.cluster.origin.consume().announced();
    let (alice_path, _alice_cam) = publish_own(&alice, "cam");
    let alice_link = attach_with_token(&alice, &relay, None);
    routed(&relay.cluster.origin.consume(), &alice_path).await;
    let (bob_path, _bob_cam) = publish_own(&bob, "cam");
    let bob_link = attach_with_token(&bob, &relay, None);
    routed(&relay.cluster.origin.consume(), &bob_path).await;

    // The filter now refuses alice, which counts once the relay decides again.
    contacts.write().expect("poisoned").remove(&alice.id());
    access.reauthorize_all();
    retracted(&mut updates, &alice_path).await;
    status_becomes(
        &alice_link,
        MediaRelayStatus::Refused(Refusal::Unauthorized),
    )
    .await;
    assert_eq!(bob_link.status().get(), MediaRelayStatus::Connected);

    // A new policy decides the live sessions again by itself.
    access.set_iroh_policy(Closed).expect("a private relay");
    retracted(&mut updates, &bob_path).await;
    status_becomes(&bob_link, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;
    alice.shutdown().await;
    bob.shutdown().await;
}

/// A policy that admits as its inner policy does, with the expiry it holds.
#[derive(Debug, Clone)]
struct WithExpiry {
    inner: Arc<dyn DynPolicy<iroh::EndpointId>>,
    expires: Arc<std::sync::RwLock<Option<SystemTime>>>,
}

impl Policy<iroh::EndpointId> for WithExpiry {
    async fn decide(&self, request: &PeerRequest<iroh::EndpointId>) -> Decision {
        let mut authorization = Policy::decide(&self.inner, request).await?;
        authorization.expires = *self.expires.read().expect("poisoned");
        Ok(authorization)
    }
}

/// A policy that decides as its inner policy does, but takes `delay` to decide a live session again.
#[derive(Debug, Clone)]
struct SlowAgain {
    inner: Arc<dyn DynPolicy<iroh::EndpointId>>,
    delay: Duration,
}

impl Policy<iroh::EndpointId> for SlowAgain {
    async fn decide(&self, request: &PeerRequest<iroh::EndpointId>) -> Decision {
        if request.event() == moq_ext_access::policy::Event::Reauthorize {
            tokio::time::sleep(self.delay).await;
        }
        Policy::decide(&self.inner, request).await
    }
}

/// A session keeps serving while its policy takes its time to decide it again.
#[tokio::test]
async fn a_slow_decision_does_not_stall_a_live_session() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::with_config(for_a_custom_policy()).start().await;
    let access = relay.access();
    access
        .set_iroh_policy(SlowAgain {
            inner: access.default_iroh_policy(),
            delay: Duration::from_secs(4),
        })
        .expect("a private relay");
    let (_endpoint, client) = relay_node().await;
    let (first, _first) = publish_own(&client, "first");
    let link = attach_with_token(&client, &relay, None);
    routed(&relay.cluster.origin.consume(), &first).await;

    access.reauthorize_all();
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Announced while the decision runs.
    let (second, _second) = publish_own(&client, "second");
    assert!(
        routed_soon(&relay.cluster.origin, &second).await,
        "the session stalled while its policy decided"
    );
    assert_eq!(link.status().get(), MediaRelayStatus::Connected);
    client.shutdown().await;
}

/// A policy update that keeps a session's rights but sets an expiry ends the session then.
#[tokio::test]
async fn a_new_expiry_alone_ends_a_live_session() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::with_config(for_a_custom_policy()).start().await;
    let expires = Arc::new(std::sync::RwLock::new(None));
    let access = relay.access();
    access
        .set_iroh_policy(WithExpiry {
            inner: access.default_iroh_policy(),
            expires: expires.clone(),
        })
        .expect("a private relay");

    let (_endpoint, client) = relay_node().await;
    let (path, _cam) = publish_own(&client, "cam");
    let mut updates = relay.cluster.origin.consume().announced();
    let link = attach_with_token(&client, &relay, None);
    routed(&relay.cluster.origin.consume(), &path).await;

    // The same rights, now until a second from now.
    *expires.write().expect("poisoned") = Some(SystemTime::now() + Duration::from_secs(1));
    access.reauthorize_all();
    retracted(&mut updates, &path).await;
    status_becomes(&link, MediaRelayStatus::Refused(Refusal::Expired)).await;
    client.shutdown().await;
}

/// A session with a token lasts at most `--max-session`, and the client gets back in with the same token.
///
/// The relay asks the client to reconnect with a GOAWAY, and the link moves to
/// a new session before the drained one is cut, so it never reports a drop or
/// a refusal.
#[tokio::test]
async fn a_token_session_lasts_at_most_max_session() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let mut config = Config::default();
    let max_session = Duration::from_secs(2);
    config.auth.max_session = max_session;
    let relay = TestRelay::with_config(config)
        .keys(&keys)
        .drain_timeout(DRAIN)
        .start()
        .await;
    let (_endpoint, holder) = relay_node().await;
    let _cam = publish_at(&holder, "tokens/cam");
    let started = tokio::time::Instant::now();
    let link = attach_with_token(
        &holder,
        &relay,
        Some(jwt(&keys, claims(&["tokens"], &[""]))),
    );
    let statuses = record_statuses(&link);
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;

    // Past the cut of the first session, before that of the second.
    tokio::time::sleep_until(started + max_session + DRAIN + Duration::from_millis(500)).await;
    moved_without_a_drop(&relay, &link, &statuses).await;
    holder.shutdown().await;
}

/// Attaches `node` to `relay` at the ticket `name`, with `token` if set.
fn attach_at_ticket(
    node: &iroh_live::Node,
    relay: &TestRelay,
    name: &str,
    token: Option<String>,
) -> iroh_live_node::MediaRelayLink {
    let url = format!("iroh://{}/{name}", relay.iroh_id)
        .parse()
        .expect("a valid URL");
    let mut config = MediaRelayConfig::new(url);
    if let Some(token) = token {
        config = config.with_token(token.parse().expect("not empty"));
    }
    node.attach_relay(config).expect("attach")
}

/// An iroh client pulls and reads a ticket with a chain that grants read and use on the ticket's path.
#[tokio::test]
async fn an_iroh_client_pulls_with_a_token_for_the_ticket_path_only() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .start()
        .await;
    let (publisher, broadcast, ticket) = start_publisher("guarded").await;
    let name = ticket.to_string();
    let path = ticket.path().to_string();

    let (_chain_endpoint, chain_holder) = relay_node().await;
    let capability = MoqCapability::new()
        .with_subscribe(prefix(&path))
        .with_pull(prefix(&path));
    let chain = delegated_chain(
        &team,
        chain_holder.id(),
        capability,
        Duration::from_secs(600),
    );
    let _chain_link = attach_at_ticket(&chain_holder, &relay, &name, Some(chain));
    let subscription = step(
        "subscribe through the ticket",
        chain_holder.subscribe(name.clone()).via(Via::Relays),
    )
    .await
    .expect("the chain holder reads the mounted broadcast");
    first_frame(&subscription.broadcast(), "catalog.json").await;

    chain_holder.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// Pulling is a right of its own: a JWT never pulls, and a chain only with `use`.
#[tokio::test]
async fn a_token_that_only_reads_the_ticket_path_does_not_pull() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .keys(&keys)
        .start()
        .await;
    let (publisher, broadcast, ticket) = start_publisher("guarded").await;
    let name = ticket.to_string();
    let path = ticket.path().to_string();

    let (_jwt_endpoint, jwt_holder) = relay_node().await;
    let token = jwt(&keys, claims(&[], &[&path]));
    let _jwt_link = attach_at_ticket(&jwt_holder, &relay, &name, Some(token));
    let (_reader_endpoint, reader) = relay_node().await;
    let capability = MoqCapability::new().with_subscribe(prefix(&path));
    let chain = delegated_chain(&team, reader.id(), capability, Duration::from_secs(600));
    let _reader_link = attach_at_ticket(&reader, &relay, &name, Some(chain));
    assert!(
        !routed_soon(&relay.cluster.origin, &path).await,
        "the relay pulled for a token that only reads the ticket's path"
    );

    let (_puller_endpoint, puller) = relay_node().await;
    let capability = MoqCapability::new()
        .with_subscribe(prefix(&path))
        .with_pull(prefix(&path));
    let chain = delegated_chain(&team, puller.id(), capability, Duration::from_secs(600));
    let _puller_link = attach_at_ticket(&puller, &relay, &name, Some(chain));
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, true).await,
        "the relay did not pull for a chain with read and use"
    );

    jwt_holder.shutdown().await;
    reader.shutdown().await;
    puller.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A session policy that admits what the relay's default admits, and lets nobody read.
#[derive(Debug)]
struct NoReads(Arc<dyn DynPolicy<iroh::EndpointId>>);

impl Policy<iroh::EndpointId> for NoReads {
    async fn decide(&self, request: &PeerRequest<iroh::EndpointId>) -> Decision {
        let mut authorization = DynPolicy::decide(&*self.0, request).await?;
        authorization.subscribe = Default::default();
        Ok(authorization)
    }
}

/// A chain with read and use does not pull a ticket that the relay's session policy keeps it from reading.
#[tokio::test]
async fn a_session_policy_that_narrows_reads_keeps_a_chain_from_pulling() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .start()
        .await;
    let access = relay.access();
    access
        .set_iroh_policy(NoReads(access.default_iroh_policy()))
        .expect("a private relay");
    let (publisher, broadcast, ticket) = start_publisher("narrowed").await;
    let name = ticket.to_string();
    let path = ticket.path().to_string();

    let (_endpoint, client) = relay_node().await;
    let capability = MoqCapability::new()
        .with_subscribe(prefix(&path))
        .with_pull(prefix(&path));
    let chain = delegated_chain(&team, client.id(), capability, Duration::from_secs(600));
    let link = attach_at_ticket(&client, &relay, &name, Some(chain));
    status_becomes(&link, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;
    assert!(
        !routed_soon(&relay.cluster.origin, &path).await,
        "the relay pulled for a session its policy lets read nothing"
    );

    client.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A pull ends when the chain that granted it expires, though the session's policy ignores tokens.
///
/// The session policy admits every client to read, so only the pull's own
/// decision holds the chain's expiry.
#[tokio::test]
async fn a_pull_ends_when_the_chain_that_granted_it_expires() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .start()
        .await;
    relay
        .access()
        .set_iroh_policy(moq_ext_access::policy::from_fn(
            |_: &PeerRequest<iroh::EndpointId>| Ok(iroh_live_node::Grant::subscribe_only()),
        ))
        .expect("a private relay");
    let (publisher, broadcast, ticket) = start_publisher("expiring").await;
    let name = ticket.to_string();
    let path = ticket.path().to_string();

    let (_endpoint, client) = relay_node().await;
    let capability = MoqCapability::new()
        .with_subscribe(prefix(&path))
        .with_pull(prefix(&path));
    let chain = delegated_chain(&team, client.id(), capability, Duration::from_secs(3));
    let _link = attach_at_ticket(&client, &relay, &name, Some(chain));
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, true).await,
        "the relay did not pull for a chain with read and use"
    );
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, false).await,
        "the pull outlived the chain that granted it"
    );

    client.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A ticket's session whose token grants nothing at the ticket's string gets no rights but reading the mount.
///
/// The decision at the ticket's path adds reading the pulled broadcast and
/// nothing else, so a token that publishes under `live` cannot publish through
/// the session, which dialed the ticket's string.
#[tokio::test]
async fn a_ticket_session_gets_no_rights_from_the_ticket_path_but_reading_it() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("guarded").await;
    let name = ticket.to_string();
    let path = ticket.path().to_string();

    // Elsewhere in the cluster, which the ticket's session must not read.
    let (_other_endpoint, other) = relay_node().await;
    let _elsewhere = publish_at(&other, "tokens/elsewhere");
    let _other_link =
        attach_with_token(&other, &relay, Some(jwt(&keys, claims(&["tokens"], &[""]))));
    routed(&relay.cluster.origin.consume(), "tokens/elsewhere").await;

    let (_endpoint, client) = relay_node().await;
    // Next to the pulled broadcast, which `live` covers when decided at the root.
    let forged = live_path(ticket.publisher(), "forged");
    let _forged = publish_at(&client, &forged);
    let _foreign = publish_at(
        &client,
        &live_path(iroh::SecretKey::generate().public(), "cam"),
    );
    let token = jwt(&keys, claims(&["live"], &[&path]));
    let _link = attach_at_ticket(&client, &relay, &name, Some(token));
    let subscription = step(
        "subscribe through the ticket",
        client.subscribe(name.clone()).via(Via::Relays),
    )
    .await
    .expect("the client reads the mounted broadcast");
    first_frame(&subscription.broadcast(), "catalog.json").await;
    assert!(!routed_soon(&relay.cluster.origin, &forged).await);
    assert!(!reads_soon(&client, "tokens/elsewhere").await);

    client.shutdown().await;
    other.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A ticket's session whose token grants more than the ticket gets the whole grant, not only the ticket's string.
#[tokio::test]
async fn a_ticket_session_with_a_token_gets_its_whole_grant() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("whole").await;
    let name = ticket.to_string();

    let (_other_endpoint, other) = relay_node().await;
    let _elsewhere = publish_at(&other, "tokens/elsewhere");
    let _other_link =
        attach_with_token(&other, &relay, Some(jwt(&keys, claims(&["tokens"], &[""]))));
    routed(&relay.cluster.origin.consume(), "tokens/elsewhere").await;

    let (_endpoint, client) = relay_node().await;
    let (own, _own) = publish_own(&client, "cam");
    let token = jwt(&keys, claims(&["live"], &[""]));
    let _link = attach_at_ticket(&client, &relay, &name, Some(token));
    routed(&relay.cluster.origin.consume(), &own).await;
    assert!(reads(&client, "tokens/elsewhere").await);

    client.shutdown().await;
    other.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// With `--auth-open-pulls` on a private relay, a session pulls only where the relay admits it to read.
#[tokio::test]
async fn open_pulls_on_a_private_relay_need_admission() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let (publisher, broadcast, ticket) = start_publisher("guarded").await;
    let name = ticket.to_string();
    let path = ticket.path().to_string();

    // A public area outside `live/`: sessions without a token may not pull.
    let mut config = principal_config(&team);
    config.auth.public_subscribe = vec!["demo".parse().expect("a prefix")];
    let relay = TestRelay::with_config(config).open_pulls().start().await;
    let (_endpoint, anonymous) = relay_node().await;
    let _link = attach_at_ticket(&anonymous, &relay, &name, None);
    let _browser = browser_at(&relay, &name, None).await;
    assert!(
        !routed_soon(&relay.cluster.origin, &path).await,
        "the relay pulled for a session that may not read the ticket's path"
    );
    anonymous.shutdown().await;

    // A public area that reads everything: any session may pull.
    let mut config = principal_config(&team);
    config.auth.public_subscribe = vec![moq_net::Prefix::all()];
    let relay = TestRelay::with_config(config).open_pulls().start().await;
    let _browser = browser_at(&relay, &name, None).await;
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, true).await,
        "the relay did not pull for an admitted reader"
    );

    drop(broadcast);
    publisher.shutdown().await;
}

/// Fetches `path` from the relay's HTTP listener and returns the status code and the body.
async fn http_get(relay: &TestRelay, path: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, relay.noq_addr.port()));
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connects to the HTTP listener");
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("writes the request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("reads the response");
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status line");
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    (status, body)
}

/// moq-relay's HTTP routes go through the same admission as WebTransport sessions.
#[tokio::test]
async fn the_http_routes_follow_the_access_mode() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .http()
        .start()
        .await;
    let _stage = relay
        .cluster
        .origin
        .route("demo/stage", origin::RouteOptions::default())
        .expect("a route");
    for path in [
        "/announced",
        "/announced/demo",
        "/fetch/demo/stage/catalog.json",
    ] {
        let (status, body) = http_get(&relay, path).await;
        assert!(
            (400..500).contains(&status),
            "{path} answered {status} without a token: {body}"
        );
    }

    let mut config = principal_config(&team);
    config.auth.public_subscribe = vec!["demo".parse().expect("a prefix")];
    let relay = TestRelay::with_config(config).http().start().await;
    let _stage = relay
        .cluster
        .origin
        .route("demo/stage", origin::RouteOptions::default())
        .expect("a route");
    let _private = relay
        .cluster
        .origin
        .route(
            live_path(iroh::SecretKey::generate().public(), "cam").as_str(),
            origin::RouteOptions::default(),
        )
        .expect("a route");
    let (status, body) = http_get(&relay, "/announced").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body.lines().collect::<Vec<_>>(), ["demo/stage"], "{body}");
}

/// On a relay with a public area, a token that does not verify is refused, never given the public area.
///
/// Without a public area a refusal and a fallback to it look the same, so
/// this checks iroh clients, WebTransport and the HTTP routes with one.
#[tokio::test]
async fn a_bad_token_never_falls_back_to_the_public_area() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let mut config = Config::default();
    config.auth.public_publish = vec!["demo".parse().expect("a prefix")];
    config.auth.public_subscribe = vec!["demo".parse().expect("a prefix")];
    let relay = TestRelay::with_config(config)
        .keys(&keys)
        .http()
        .start()
        .await;
    let _stage = relay
        .cluster
        .origin
        .route("demo/stage", origin::RouteOptions::default())
        .expect("a route");
    let forged = jwt(&signing_keys(), claims(&["demo"], &[""]));

    // Without a token, each transport gets the public area.
    let (status, body) = http_get(&relay, "/announced/demo").await;
    assert_eq!(status, 200, "{body}");
    let (_anonymous_endpoint, anonymous) = relay_node().await;
    let _anonymous_cam = publish_at(&anonymous, "demo/anonymous");
    let _anonymous_link = attach_with_token(&anonymous, &relay, None);
    routed(&relay.cluster.origin.consume(), "demo/anonymous").await;

    // With a forged one, none does.
    let (status, body) = http_get(&relay, &format!("/announced/demo?jwt={forged}")).await;
    assert!((400..500).contains(&status), "answered {status}: {body}");
    let _browser = browser_publishing(&relay, "demo/browser", &forged).await;
    assert!(!routed_soon(&relay.cluster.origin, "demo/browser").await);
    let (_endpoint, client) = relay_node().await;
    let _cam = publish_at(&client, "demo/forged");
    let link = attach_with_token(&client, &relay, Some(forged));
    status_becomes(&link, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;
    assert!(!routed_soon(&relay.cluster.origin, "demo/forged").await);
    anonymous.shutdown().await;
    client.shutdown().await;
}

/// A browser that presents its JWT as `?token=` gets what the token grants, never the public area.
///
/// An iroh client's `?token=` is a credential, so a browser's must not be
/// ignored and leave it in the public area. The token grants `studio`, so
/// the browser cannot publish in the public area.
#[tokio::test]
async fn a_browsers_token_query_is_a_credential() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::with_config(public_area())
        .keys(&keys)
        .start()
        .await;
    let browser = moq_tokio::origin::spawn();
    let _route = browser
        .route("demo/browser", origin::RouteOptions::default())
        .expect("broadcast");
    let _studio = browser
        .route("studio/browser", origin::RouteOptions::default())
        .expect("broadcast");
    let mut url = relay.url();
    url.query_pairs_mut()
        .append_pair("token", &jwt(&keys, claims(&["studio"], &[""])));
    let connection = noq_client().with_publisher(browser.consume()).connect(url);
    // Held, since dropping the connection would close the session.
    let _session = tokio::time::timeout(TIMEOUT, connection.into_future()).await;
    routed(&relay.cluster.origin.consume(), "studio/browser").await;
    assert!(
        !routed_soon(&relay.cluster.origin, "demo/browser").await,
        "a browser with ?token= was admitted to the public area"
    );
}

/// A chain bound to one device is refused from another, which holds no key it names.
#[tokio::test]
async fn a_chain_for_another_device_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let relay = TestRelay::with_config(principal_config(&team))
        .start()
        .await;
    let (_owner_endpoint, owner) = relay_node().await;
    let (_thief_endpoint, thief) = relay_node().await;
    let capability = MoqCapability::new().with_publish(prefix("tokens"));
    let chain = delegated_chain(&team, owner.id(), capability, Duration::from_secs(600));

    let _stolen_cam = publish_at(&thief, "tokens/stolen");
    let stolen = attach_with_token(&thief, &relay, Some(chain.clone()));
    status_becomes(&stolen, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;
    assert!(!routed_soon(&relay.cluster.origin, "tokens/stolen").await);
    let _owned_cam = publish_at(&owner, "tokens/owned");
    let _owned = attach_with_token(&owner, &relay, Some(chain));
    routed(&relay.cluster.origin.consume(), "tokens/owned").await;
    owner.shutdown().await;
    thief.shutdown().await;
}

/// A browser's token session ends at `--max-session`, and a browser JWT valid past `--max-token-lifetime` is refused.
#[tokio::test]
async fn a_browser_keeps_to_the_token_bounds() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let mut config = Config::default();
    config.auth.max_session = Duration::from_secs(2);
    config.auth.max_token_lifetime = Duration::from_secs(2 * 3600);
    let relay = TestRelay::with_config(config).keys(&keys).start().await;
    let mut updates = relay.cluster.origin.consume().announced();

    let _bounded = browser_publishing(
        &relay,
        "studio/bounded",
        &jwt(&keys, claims(&["studio"], &[""])),
    )
    .await;
    routed(&relay.cluster.origin.consume(), "studio/bounded").await;
    // moq-relay closes the session as expired at the bound; no reconnect here.
    retracted(&mut updates, "studio/bounded").await;

    let long = jwt(
        &keys,
        expiring_at(
            claims(&["studio"], &[""]),
            SystemTime::now() + Duration::from_secs(3 * 3600),
        ),
    );
    let _long = browser_publishing(&relay, "studio/long", &long).await;
    assert!(
        !routed_soon(&relay.cluster.origin, "studio/long").await,
        "a token past --max-token-lifetime was admitted"
    );
}

/// The relay refuses a session that names a ticket whose peer does not own its path, on every transport.
///
/// Mallory pushes her own broadcast and shares a ticket that names a friend
/// at her path. Served, the viewer would take her broadcast for the friend's.
#[tokio::test]
async fn a_ticket_whose_peer_does_not_own_its_path_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().http().start().await;
    let (_mallory_endpoint, mallory) = relay_node().await;
    let (path, _published) = publish_own(&mallory, "cam");
    let _push = connected(
        &mallory,
        MediaRelayConfig::iroh(relay.iroh_id).with_mode(MediaRelayMode::PublishOnly),
    )
    .await;
    routed(&relay.cluster.origin.consume(), &path).await;
    let friend = iroh::SecretKey::generate().public();
    let forged = iroh_live::BroadcastTicket::at(friend, moq_net::Path::new(&path).expect("a path"));
    let name = forged.to_string();

    let (_viewer_endpoint, viewer) = relay_node().await;
    let url = format!("iroh://{}/{name}", relay.iroh_id)
        .parse()
        .expect("a valid URL");
    let link = viewer
        .attach_relay(MediaRelayConfig::new(url))
        .expect("attach");
    status_becomes(&link, MediaRelayStatus::Refused(Refusal::Unauthorized)).await;

    let browser = moq_tokio::origin::spawn();
    let mut url = relay.url();
    url.set_path(&name);
    let _session = tokio::time::timeout(
        TIMEOUT,
        noq_client()
            .with_subscriber(browser.clone())
            .connect(url)
            .into_future(),
    )
    .await;
    assert!(
        !routed_soon(&browser, "").await,
        "a browser read the forged ticket"
    );
    for path in [
        format!("/announced/{name}"),
        format!("/fetch/{name}/catalog.json"),
    ] {
        let (status, body) = http_get(&relay, &path).await;
        assert!(
            (400..500).contains(&status),
            "{path} answered {status}: {body}"
        );
    }

    viewer.shutdown().await;
    mallory.shutdown().await;
}

/// Dials `relay` as a bare iroh client whose setup path carries `query`.
///
/// A client outside iroh-live may put its token there, though moq-lite-07
/// carries one in its SETUP. Returns whether the relay still serves the
/// session after a second.
async fn admits_query(relay: &TestRelay, query: &str) -> bool {
    let endpoint = endpoint().await;
    let transport = moq_transport_iroh::Transport::connect(&endpoint, relay.iroh_id)
        .await
        .expect("dials the relay");
    let url = format!("moqt://iroh/?{query}").parse().expect("a URL");
    let connected = moq_net::Client::new()
        .with_url(url)
        .connect(moq_net::clock::Instant::now(), transport)
        .await;
    let Ok((session, driver)) = connected else {
        return false;
    };
    let _driver = AbortOnDropHandle::new(tokio::spawn(async move {
        moq_net::clock::run(driver).await;
    }));
    let served = tokio::time::timeout(Duration::from_secs(1), session.closed())
        .await
        .is_err();
    endpoint.close().await;
    served
}

/// An iroh client that presents two different tokens is refused, though each verifies.
#[tokio::test]
async fn an_iroh_client_that_presents_two_tokens_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;
    let first = jwt(&keys, claims(&["tokens"], &[""]));
    let second = jwt(&keys, claims(&["other"], &[""]));
    assert!(
        admits_query(&relay, &format!("jwt={first}&token={first}")).await,
        "the same token twice was refused"
    );
    assert!(
        !admits_query(&relay, &format!("jwt={first}&token={second}")).await,
        "two different tokens were admitted"
    );
}
