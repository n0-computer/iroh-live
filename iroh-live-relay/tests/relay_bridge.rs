//! The relay's bridging, pulls and admission, over real connections.
//!
//! Endpoints use `MinimalPreset` and a shared `MemoryLookup`, so no test
//! needs network discovery. Each test binds its own relay and endpoints, on
//! random ports and with fresh keys, and each endpoint has its own entry in
//! the lookup. The tests therefore share nothing and run in parallel.

use std::{
    collections::BTreeSet,
    future::IntoFuture,
    sync::Arc,
    time::{Duration, SystemTime},
};

use iroh::protocol::AcceptError;
use iroh_live::{
    layout::LiveLayout,
    media::{PlayerConfig, SubscriptionExt, VideoEncoding, VideoRendition, VideoSource, video},
};
use iroh_live_node::{
    Audience, Error, LinkKind, Reach, Refusal, RelayConfig, RelayStatus,
    test_util::{TIMEOUT, TestNode, announcement, endpoint, lookup, retracted, step},
};
use iroh_live_relay::{
    Access, Config, OwnPaths, Relay,
    pull::{Client, Limits, Pulls},
};
use moq_auth::{Algorithm, Claims, Key, KeySet};
use moq_ext_access::policy::{
    Chain, Closed, Decision, DynPolicy, MoqCapability, PeerRequest, Policy,
};
use moq_net::origin;
use moq_relay::cluster::Cluster;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::{Watchable, Watcher};
use tempfile::NamedTempFile;
use tracing::{debug, info};

/// A relay: noq server, iroh endpoint and cluster.
///
/// Its tasks end with it, so a test that panics takes its relay along.
struct TestRelay {
    /// Runs moq-relay: its listener, cluster and sessions.
    _relay_task: AbortOnDropHandle<()>,
    /// Accepts iroh clients.
    _iroh_router: iroh::protocol::Router,
    cluster: Cluster,
    noq_addr: std::net::SocketAddr,
    iroh_id: iroh::EndpointId,
    /// The file the relay reads its JWT keys from, if it verifies JWTs.
    keys_file: Option<NamedTempFile>,
    /// The access state of an iroh-live relay, `None` for one that admits anyone.
    access: Option<Access>,
}

/// The settings a [`TestRelay`] starts with.
///
/// [`TestRelay::open`], [`TestRelay::shipped`] and [`TestRelay::with_config`]
/// create one, and [`start`](Self::start) binds the relay.
struct TestRelayBuilder {
    /// The config of an iroh-live relay, `None` for a moq-relay that admits anyone.
    config: Option<Config>,
    /// The file `config` names as its `--auth-key`.
    keys_file: Option<NamedTempFile>,
    /// Whether QUIC and the web listener share a fixed port.
    http: bool,
    secret_key: Option<iroh::SecretKey>,
}

impl TestRelay {
    /// Returns a builder for a moq-relay that lets anyone publish anywhere.
    ///
    /// The forgery tests use it as the relay a node must not trust.
    fn open() -> TestRelayBuilder {
        TestRelayBuilder {
            config: None,
            keys_file: None,
            http: false,
            secret_key: None,
        }
    }

    /// Returns a builder for a relay with the admission `iroh_live_relay::run` uses with `--auth-open`.
    ///
    /// [`keys`](TestRelayBuilder::keys) makes it private instead.
    fn shipped() -> TestRelayBuilder {
        let mut config = Config::default();
        config.auth.open = true;
        Self::with_config(config)
    }

    /// Returns a builder for a relay that decides sessions as `iroh_live_relay::run` does with `config`.
    fn with_config(config: Config) -> TestRelayBuilder {
        TestRelayBuilder {
            config: Some(config),
            ..Self::open()
        }
    }

    /// Returns the access state of an iroh-live relay.
    fn access(&self) -> &Access {
        self.access.as_ref().expect("an iroh-live relay")
    }

    /// Replaces the keys in the relay's key file, as an operator rotating them would.
    fn rotate_keys(&self, keys: &KeySet) {
        let file = self.keys_file.as_ref().expect("a relay with keys");
        keys.to_file(file.path()).expect("writes the keys");
    }

    /// Returns the URL that pins the relay's certificate through its fingerprint.
    ///
    /// Only a relay started with [`http`](TestRelayBuilder::http) serves the fingerprint.
    fn http_url(&self) -> url::Url {
        format!("http://localhost:{}", self.noq_addr.port())
            .parse()
            .expect("valid url")
    }

    /// Returns the WebTransport URL a browser would dial.
    fn url(&self) -> url::Url {
        format!("https://localhost:{}", self.noq_addr.port())
            .parse()
            .expect("valid url")
    }
}

impl TestRelayBuilder {
    /// Verifies JWTs with `keys`, as `--auth-key` with a file of them does, in place of `--auth-open`.
    fn keys(mut self, keys: &KeySet) -> Self {
        let file = tempfile::Builder::new()
            .suffix(".json")
            .tempfile()
            .expect("a temp file");
        keys.to_file(file.path()).expect("writes the keys");
        let config = self.iroh_live_config();
        config.auth.key = Some(file.path().to_owned());
        config.auth.open = false;
        self.keys_file = Some(file);
        self
    }

    /// Pulls the ticket a session names in its path, as `--open-pulls` does.
    fn open_pulls(mut self) -> Self {
        self.iroh_live_config().open_pulls = true;
        self
    }

    /// Binds QUIC and the web listener to one free port, which serves HTTP.
    ///
    /// A client dials it as [`http_url`](TestRelay::http_url): moq-tokio
    /// fetches the certificate's fingerprint there and pins the self-signed
    /// certificate.
    fn http(mut self) -> Self {
        self.http = true;
        self
    }

    /// Binds the relay's iroh endpoint with `secret_key`.
    fn secret_key(mut self, secret_key: iroh::SecretKey) -> Self {
        self.secret_key = Some(secret_key);
        self
    }

    /// Returns the config of the iroh-live relay this builds.
    fn iroh_live_config(&mut self) -> &mut Config {
        self.config
            .as_mut()
            .expect("an iroh-live relay, not an open moq-relay")
    }

    /// Starts the relay.
    async fn start(self) -> TestRelay {
        let endpoint = iroh::Endpoint::builder(iroh_live_node::MinimalPreset)
            .address_lookup(lookup().clone())
            .secret_key(self.secret_key.unwrap_or_else(iroh::SecretKey::generate))
            .bind()
            .await
            .expect("bind relay iroh");
        lookup().add_endpoint_info(endpoint.addr());
        let port = if self.http { free_port() } else { 0 };
        let bind = std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port));
        let Some(mut config) = self.config else {
            return start_open(endpoint, bind, self.http).await;
        };
        let iroh_id = endpoint.id();
        config.bind = bind;
        config.pull_limits = lingering();
        let relay = Relay::bind(config, endpoint.clone())
            .await
            .expect("a valid relay config")
            .with_signals(false);
        let iroh_router = relay
            .mount(iroh::protocol::Router::builder(endpoint))
            .spawn();
        let cluster = relay.cluster().clone();
        let noq_addr = relay.quic_addr();
        let access = relay.access().clone();
        let relay_task = AbortOnDropHandle::new(tokio::spawn(async move {
            relay.run().await.expect("relay failed");
        }));
        TestRelay {
            _relay_task: relay_task,
            _iroh_router: iroh_router,
            cluster,
            noq_addr,
            iroh_id,
            keys_file: self.keys_file,
            access: Some(access),
        }
    }
}

/// Starts a moq-relay on `bind` that lets anyone publish anywhere, with iroh clients on `endpoint`.
///
/// With `http`, it also serves its certificate's fingerprint on `bind`.
async fn start_open(endpoint: iroh::Endpoint, bind: std::net::SocketAddr, http: bool) -> TestRelay {
    let iroh_id = endpoint.id();
    let mut relay_config = moq_relay::Config::default();
    relay_config.listen.bind = Some(moq_tokio::listen::Bind::Addr(bind));
    if http {
        relay_config.web.http.listen = Some(bind);
    }
    relay_config.listen.tls.generate = vec!["localhost".into()];
    relay_config.auth.public = vec![moq_net::Prefix::all()];
    let relay = moq_relay::Relay::load(relay_config)
        .await
        .expect("load relay")
        .with_signals(false);
    let cluster = relay.cluster().clone();
    let noq_addr = relay.quic_addr().expect("a quic listener");
    // moq-tokio's server has no iroh backend, so iroh clients come in
    // through a handler.
    let mut router = iroh::protocol::Router::builder(endpoint);
    for alpn in moq_transport_iroh::alpns() {
        router = router.accept(alpn, OpenSessions(cluster.clone()));
    }
    let ready = relay.ready();
    let relay_task = AbortOnDropHandle::new(tokio::spawn(async move {
        relay.run().await.expect("relay failed");
    }));
    ready.wait().await.expect("relay ready");
    TestRelay {
        _relay_task: relay_task,
        _iroh_router: router.spawn(),
        cluster,
        noq_addr,
        iroh_id,
        keys_file: None,
        access: None,
    }
}

/// Returns the info of a track on the millisecond scale, which the relay ages groups on.
fn timed() -> moq_net::track::Info {
    moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Returns the current time, for a frame of a [`timed`] track.
fn now() -> moq_net::Timestamp {
    moq_net::Timestamp::from(moq_net::time::Instant::now())
}

/// Returns a port that is free for both UDP and TCP right now.
///
/// The relay's QUIC listener and its web listener share the port, since an
/// `http://` client fetches the fingerprint from the port it dials.
fn free_port() -> u16 {
    for _ in 0..16 {
        let udp =
            std::net::UdpSocket::bind((std::net::Ipv6Addr::UNSPECIFIED, 0)).expect("bind udp");
        let port = udp.local_addr().expect("an address").port();
        if std::net::TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, port)).is_ok() {
            return port;
        }
    }
    panic!("no port free for both UDP and TCP");
}

/// A protocol handler that lets every iroh client publish and subscribe anywhere.
///
/// The relay the forgery tests use as one a node must not trust.
#[derive(derive_more::Debug, Clone)]
struct OpenSessions(#[debug(skip)] Cluster);

impl iroh::protocol::ProtocolHandler for OpenSessions {
    async fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        let transport =
            moq_transport_iroh::Transport::new(connection).map_err(AcceptError::from_err)?;
        let handshake = moq_net::Server::new()
            .handshake(moq_net::time::Instant::now(), transport)
            .await
            .map_err(AcceptError::from_err)?;
        let (_session, driver) = handshake
            .with_publisher(self.0.origin.consume())
            .with_subscriber(self.0.origin.clone())
            .ok()
            .await
            .map_err(AcceptError::from_err)?;
        let err = moq_net::time::run(driver).await;
        debug!(error = %err, "iroh session ended");
        Ok(())
    }
}

/// Builds a noq client that trusts the relay's self-signed certificate.
fn noq_client() -> moq_tokio::Client {
    let mut connect = moq_tokio::connect::Config::default();
    connect.tls.insecure = Some(true);
    connect
        .init(moq_tokio::quic::Config::default())
        .expect("init client")
        .with_reconnect(false)
}

/// Waits for a dialed connection to complete its MoQ handshake.
async fn established(connection: moq_tokio::Connecting) -> moq_tokio::Connection {
    step("connect timeout", connection.into_future())
        .await
        .expect("connect")
}

/// Resolves the broadcast an origin serves at `path`, once it has a route.
async fn routed_broadcast(
    consumer: &origin::Consumer,
    path: &str,
) -> Result<moq_net::broadcast::Consumer, moq_net::Error> {
    consumer
        .follow(path, None)?
        .available()
        .await?
        .ok_or(moq_net::Error::Closed)
}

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

/// Returns the default layout's path of `peer`'s broadcast `name`.
fn live_path(peer: iroh::EndpointId, name: &str) -> String {
    LiveLayout::default()
        .path(peer, name)
        .expect("a valid broadcast name")
        .to_string()
}

/// Publishes a generated video broadcast as `name` on `node`.
fn publish_video(node: &iroh_live::Node, name: &str) -> iroh_live::media::LocalBroadcast {
    let broadcast: iroh_live::media::LocalBroadcast =
        LiveLayout::default().publish(node, name).expect("publish");
    let source = VideoSource::test_pattern(
        video::Size::new(320, 240),
        video::FrameRate::new(30, 1).expect("a valid rate"),
    )
    .expect("the pattern thread starts");
    broadcast
        .set_video(source, VideoEncoding::single(VideoRendition::new("video")))
        .expect("set video");
    broadcast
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
            let node = iroh_live::Node::new(sub_ep.clone(), trusting());
            let broadcast = step("subscribe timeout", async {
                let session = node.connect(relay.iroh_id).await?;
                let subscription = session.subscribe(path.as_str()).await?;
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
            let node = TestNode::spawn(LiveLayout::default().config()).await;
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
    let link = node.attach_relay(RelayConfig::new(url)).expect("attach");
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

/// Returns a node config that lets every peer publish anything, a relay it dials included.
///
/// A live node's own policy keeps a peer to `live/<its id>/`, and a relay
/// forwards everyone's broadcasts.
fn trusting() -> iroh_live::NodeConfig {
    iroh_live::NodeConfig::default().with_policy(iroh_live::node::policy::Open(
        iroh_live_node::Grant::everything(),
    ))
}

/// Returns the default pull limits with a linger of [`PULL_LINGER`].
fn lingering() -> Limits {
    let mut limits = Limits::default();
    limits.linger = PULL_LINGER;
    limits
}

/// How long an unwatched pull lingers in these tests.
const PULL_LINGER: Duration = Duration::from_millis(200);

/// Starts an iroh publisher with a video broadcast, and returns a ticket to it.
async fn start_publisher(
    name: &str,
) -> (
    TestNode,
    iroh_live::media::LocalBroadcast,
    iroh_live::BroadcastTicket,
) {
    let node = TestNode::spawn(LiveLayout::default().config()).await;
    let broadcast = publish_video(&node.node, name);
    let ticket = LiveLayout::default()
        .ticket(node.id(), name)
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
        .strip_prefix("irl:")
        .map(|rest| format!("IRL:{}", rest.to_ascii_uppercase()))
        .expect("a ticket serializes with its scheme");
    assert_ne!(bare, canonical);

    let pulls = Pulls::new(endpoint().await, relay.cluster.clone()).with_limits(lingering());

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
    let pulls = Pulls::new(pull_ep, relay.cluster.clone()).with_limits(lingering());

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

    let pulls = Pulls::new(endpoint().await, relay.cluster.clone()).with_limits(lingering());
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
        node.subscribe("anon/browser-stream", Reach::Relays),
    )
    .await
    .expect("subscribe through the relay");
    let frame = first_frame(&subscription.broadcast(), "data").await;
    assert_eq!(&frame.payload[..], b"from-the-browser");
    let serving = subscription.serving_link().expect("a serving link");
    assert_eq!(serving.kind, LinkKind::Relay);
    // Detaching withdraws what the relay taught the route table.
    let mut updates = node.origin().announced();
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
    assert_eq!(link.status().get(), RelayStatus::Detached);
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
    let link = connected(&client, RelayConfig::iroh(relay_id)).await;
    routed(&cluster.origin.consume(), &path).await;
    assert!(greeted(&client_endpoint, relay_id).await);

    relay_task.abort();
    assert!(relay_task.await.expect_err("aborted").is_cancelled());
    // The live session closes, and the link's redials are refused.
    let mut status = link.status();
    step("the relay session outlived its relay", async {
        while status.get() == RelayStatus::Connected {
            status.updated().await.expect("link gone");
        }
    })
    .await;
    assert!(!connects_soon(&link).await, "a redial got back in");
    let (_late_endpoint, late) = relay_node().await;
    let late_link = late
        .attach_relay(RelayConfig::iroh(relay_id))
        .expect("attach");
    assert!(!connects_soon(&late_link).await, "a new session got in");
    // The caller's own protocol still answers on the same router.
    assert!(greeted(&client_endpoint, relay_id).await);

    client.shutdown().await;
    late.shutdown().await;
}

/// Reports whether `link` connects within two seconds.
async fn connects_soon(link: &iroh_live_node::RelayLink) -> bool {
    let mut status = link.status();
    tokio::time::timeout(Duration::from_secs(2), async {
        while status.get() != RelayStatus::Connected {
            status.updated().await.expect("link gone");
        }
    })
    .await
    .is_ok()
}

/// Binds a node for the relay-link tests.
///
/// It only dials. Mount it with [`serve`] to accept sessions.
async fn relay_node() -> (iroh::Endpoint, iroh_live::Node) {
    let endpoint = endpoint().await;
    let node = iroh_live::Node::new(endpoint.clone(), LiveLayout::default().config());
    (endpoint, node)
}

/// Attaches `node` to `relay` and waits for the link to connect.
async fn attached(node: &iroh_live::Node, relay: &TestRelay) -> iroh_live_node::RelayLink {
    connected(node, RelayConfig::iroh(relay.iroh_id)).await
}

/// Attaches `node` to the relay `config` names and waits for the link to connect.
async fn connected(node: &iroh_live::Node, config: RelayConfig) -> iroh_live_node::RelayLink {
    let link = node.attach_relay(config).expect("attach");
    let mut status = link.status();
    step("the relay link never connected", async {
        while status.get() != RelayStatus::Connected {
            status.updated().await.expect("link gone");
        }
    })
    .await;
    link
}

/// Writes a counter from `first` every few milliseconds into the track `data` of `broadcast`.
fn counter(broadcast: &moq_net::broadcast::Producer, first: u64) -> AbortOnDropHandle<()> {
    let mut track = broadcast
        .create_track("data", timed().with_max_age(Duration::from_secs(5)))
        .expect("track");
    AbortOnDropHandle::new(tokio::spawn(async move {
        for n in first.. {
            if track
                .write_frame(moq_net::frame::Frame::new(now(), n.to_be_bytes().to_vec()))
                .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }))
}

/// Waits until `origin` has a route to `path`.
async fn routed(origin: &origin::Consumer, path: &str) {
    tokio::time::timeout(TIMEOUT, routed_broadcast(origin, path))
        .await
        .unwrap_or_else(|_| panic!("{path} was never routed"))
        .expect("the origin closed");
}

/// Gives a relay's route to a path that a direct route already serves time to arrive.
///
/// Waits until the relay routes `path`, so only the hop from the relay to the
/// node is left. The node's route table announces only the best route of a
/// path, so the relay's second route there cannot be waited for. The relay
/// link is connected, and a moment is plenty on loopback.
async fn relay_route_arrives(relay: &TestRelay, path: &str) {
    routed(&relay.cluster.origin.consume(), path).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// Reports whether `origin` routes `path` within a second.
async fn routed_soon(origin: &origin::Producer, path: &str) -> bool {
    tokio::time::timeout(
        Duration::from_secs(1),
        routed_broadcast(&origin.consume(), path),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .is_some()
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
    let ticket = LiveLayout::default()
        .ticket(publisher.id(), "studio")
        .expect("a valid broadcast name");
    let subscription = step(
        "subscribe timeout",
        viewer.subscribe(ticket.path(), Reach::Relays),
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
    let members = Watchable::new(BTreeSet::from([relay.iroh_id]));
    let public = node
        .publish(live_path(node.id(), "public"), Audience::Granted)
        .expect("publish");
    let _public = counter(public.broadcast(), 0);
    let peers = node
        .publish(
            live_path(node.id(), "peers"),
            Audience::Peers(members.clone()),
        )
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
        .attach_relay(RelayConfig::iroh(relay.iroh_id).with_consume(false))
        .expect("attach");

    link.detach().await;
    // The detached link feeds nothing, so a relay subscribe fails.
    let err = step(
        "a relay subscribe with no consuming relay waited",
        node.subscribe("anything", Reach::Relays),
    )
    .await
    .expect_err("resolved without a relay");
    assert!(matches!(err, Error::NoRoute { .. }), "{err:#}");

    let mut status = consume_only.status();
    step("shutdown hung", node.shutdown()).await;
    step("a relay link outlived its node's shutdown", async {
        while status.get() != RelayStatus::Detached {
            status.updated().await.expect("link gone");
        }
    })
    .await;
}

/// A subscription ends with its direct session, and asking again finds the relay.
///
/// It does not move over on its own, since a relay route cannot vouch for the publisher.
#[tokio::test]
async fn losing_the_direct_session_moves_a_subscription_to_the_relay() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().start().await;
    let TestNode {
        node: alice,
        router: _alice_router,
        ..
    } = TestNode::spawn(LiveLayout::default().config()).await;
    let publication = alice
        .publish(live_path(alice.id(), "cam"), Audience::Granted)
        .expect("publish");
    let _writer = counter(publication.broadcast(), 0);
    let _alice_link = attached(&alice, &relay).await;

    let (_bob_endpoint, bob) = relay_node().await;
    let subscription = step(
        "subscribe timeout",
        bob.subscribe(publication.path(), Reach::Direct(alice.endpoint().id())),
    )
    .await
    .expect("subscribe");
    let mut reader = subscribed(&subscription.broadcast()).await;
    let _bob_link = attached(&bob, &relay).await;
    relay_route_arrives(&relay, publication.path().as_str()).await;

    subscription
        .session()
        .expect("served directly")
        .close(moq_net::Error::Cancel);
    step("the subscription outlived its direct session", async {
        while let Ok(Some(_)) = reader.recv_group().await {}
    })
    .await;

    let again = step(
        "subscribe timeout",
        bob.subscribe(publication.path(), Reach::Relays),
    )
    .await
    .expect("subscribe through the relay");
    subscribed(&again.broadcast()).await;
    assert_eq!(
        again.serving_link().map(|link| link.kind),
        Some(LinkKind::Relay),
        "not served by the relay"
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
    } = TestNode::spawn(LiveLayout::default().config()).await;
    let publication = alice
        .publish(live_path(alice.id(), "cam"), Audience::Granted)
        .expect("publish");
    let _writer = counter(publication.broadcast(), 0);

    // Mallory, a browser-like client, publishes at Alice's path, declaring
    // Alice's hop.
    let (mallory, mallory_driver) =
        origin::Producer::new(origin::Config::new(hop_of(alice_endpoint.id())));
    let _mallory_driver = AbortOnDropHandle::new(tokio::spawn(async move {
        moq_net::time::run(mallory_driver).await;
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
        bob.subscribe(publication.path(), Reach::Direct(alice.endpoint().id())),
    )
    .await
    .expect("subscribe");
    let mut reader = subscribed(&subscription.broadcast()).await;
    let _bob_link = attached(&bob, &relay).await;
    relay_route_arrives(&relay, publication.path().as_str()).await;

    subscription
        .session()
        .expect("served directly")
        .close(moq_net::Error::Cancel);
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
        .publish(
            LiveLayout::default()
                .path(mallory.id(), "cam")
                .expect("a path"),
            Audience::Granted,
        )
        .expect("publish");
    let _own = counter(own.broadcast(), 0);
    let forged_path = format!("live/{alice}/cam");
    let room_path = format!("rooms/{alice}/topic/cam");
    let forged = mallory
        .publish(forged_path.as_str(), Audience::Granted)
        .expect("publish at alice's path");
    let _forged = counter(forged.broadcast(), 0);
    let room_forged = mallory
        .publish(room_path.as_str(), Audience::Granted)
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
        viewer.subscribe("anon/browser-stream", iroh_live_node::Reach::Relays),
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
    for dialed in [format!("live/{alice}"), format!("rooms/{alice}/topic")] {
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
                moq_tokio::Error::MoqNet(moq_net::Error::Session(
                    moq_net::SessionError::Unauthorized
                ))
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
        format!("rooms/{alice}/topic/cam"),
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
    let second = LiveLayout::default()
        .ticket(publisher.id(), "second")
        .expect("a valid broadcast name");
    let (first_name, second_name) = (first.to_string(), second.to_string());

    let pull_ep = endpoint().await;
    let pull_id = pull_ep.id();
    let pulls = Pulls::new(pull_ep, relay.cluster.clone()).with_limits(lingering());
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
    let pulls = Pulls::new(endpoint().await, relay.cluster.clone()).with_limits(lingering());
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
            &iroh_live_rooms::RoomTicket::generate(),
            Some("alice".into()),
        )
        .await
        .expect("join");
    let topic = room_a.ticket().topic_id();
    let cam_path = format!("rooms/{}/{topic}/cam", bob.node.id());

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
    routed(&alice.node.origin(), cam_path.as_str()).await;

    let room_b = bob
        .rooms
        .join(&room_a.ticket(), Some("bob".into()))
        .await
        .expect("join");
    let cam: moq_net::broadcast::Producer = room_b.publish("cam").expect("publish");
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

/// A relay link over QUIC, through moq-tokio, publishes one node's broadcast to another.
///
/// Both nodes dial `http://`, which pins the relay's self-signed certificate.
/// `https://` and `moqt://` take the same moq-tokio path, but verify against
/// the system's roots, which a test certificate is not in.
#[tokio::test]
async fn a_relay_link_over_quic_carries_a_broadcast() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::open().http().start().await;

    let (_publisher_endpoint, publisher) = relay_node().await;
    let _publisher_link = connected(
        &publisher,
        RelayConfig::new(relay.http_url()).with_consume(false),
    )
    .await;
    let _broadcast = publish_video(&publisher, "studio");
    let path = live_path(publisher.id(), "studio");
    routed(&relay.cluster.origin.consume(), &path).await;

    let (_viewer_endpoint, viewer) = relay_node().await;
    let link = connected(&viewer, RelayConfig::new(relay.http_url())).await;
    let subscription = step("subscribe timeout", viewer.subscribe(path, Reach::Relays))
        .await
        .expect("subscribe through the relay");
    first_frame(&subscription.broadcast(), "catalog.json").await;
    let serving = subscription.serving_link().expect("a serving link");
    assert_eq!(serving.kind, LinkKind::Relay);
    assert_eq!(serving.id, link.id());

    viewer.shutdown().await;
    publisher.shutdown().await;
}

/// Returns a key set of one fresh signing key.
fn signing_keys() -> KeySet {
    let key = Key::generate(Algorithm::HS256, None).expect("a key");
    KeySet {
        keys: vec![Arc::new(key)],
    }
}

/// Returns claims that publish under `publish`, read under `subscribe`, and expire in an hour.
///
/// An empty prefix covers every path. A private relay refuses tokens that
/// never expire.
fn claims(publish: &[&str], subscribe: &[&str]) -> Claims {
    let claims = Claims::default()
        .with_publish(publish.iter().map(|path| prefix(path)))
        .with_subscribe(subscribe.iter().map(|path| prefix(path)));
    expiring_at(claims, SystemTime::now() + Duration::from_secs(3600))
}

/// Returns `claims` with their expiry set to `at`.
fn expiring_at(mut claims: Claims, at: SystemTime) -> Claims {
    claims.expires = Some(at.try_into().expect("after 1970"));
    claims
}

/// Signs `claims` with `keys` into a JWT.
fn jwt(keys: &KeySet, claims: Claims) -> String {
    keys.sign(&claims).expect("signed")
}

/// Attaches `node` to `relay` with `token`.
fn attach_with_token(
    node: &iroh_live::Node,
    relay: &TestRelay,
    token: Option<String>,
) -> iroh_live_node::RelayLink {
    let mut config = RelayConfig::iroh(relay.iroh_id);
    if let Some(token) = token {
        config = config.with_token(token.parse().expect("not empty"));
    }
    node.attach_relay(config).expect("attach")
}

/// A token in an `iroh://` URL's query is presented, as it is on an https link.
#[tokio::test]
async fn an_iroh_url_presents_the_token_in_its_query() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;

    let (_endpoint, holder) = relay_node().await;
    let granted = holder
        .publish("tokens/cam", Audience::Granted)
        .expect("publish");
    let _granted = counter(granted.broadcast(), 0);
    let url = format!(
        "iroh://{}/?jwt={}",
        relay.iroh_id,
        jwt(&keys, claims(&["tokens"], &[""]))
    )
    .parse()
    .expect("a url");
    let _link = holder.attach_relay(RelayConfig::new(url)).expect("attach");
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;

    holder.shutdown().await;
}

/// With a key, an iroh client's valid token decides what it publishes, and nothing more.
///
/// The relay is private, so a client without a token is refused, own paths
/// included.
#[tokio::test]
async fn an_iroh_client_with_a_valid_token_publishes_where_it_allows() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;

    let (_endpoint, holder) = relay_node().await;
    let granted = holder
        .publish("tokens/cam", Audience::Granted)
        .expect("publish");
    let _granted = counter(granted.broadcast(), 0);
    let own = holder
        .publish(
            LiveLayout::default()
                .path(holder.id(), "cam")
                .expect("a path"),
            Audience::Granted,
        )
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

    // Without a token, a private relay refuses the client.
    let (_plain_endpoint, plain) = relay_node().await;
    let plain_own = plain
        .publish(
            LiveLayout::default()
                .path(plain.id(), "cam")
                .expect("a path"),
            Audience::Granted,
        )
        .expect("publish");
    let _plain_own = counter(plain_own.broadcast(), 0);
    let plain_tokens = plain
        .publish("tokens/screen", Audience::Granted)
        .expect("publish");
    let _plain_tokens = counter(plain_tokens.broadcast(), 0);
    let _plain_link = attach_with_token(&plain, &relay, None);
    assert!(!routed_soon(&relay.cluster.origin, plain_own.path().as_str()).await);
    assert!(!routed_soon(&relay.cluster.origin, "tokens/screen").await);

    holder.shutdown().await;
    plain.shutdown().await;
}

/// With a key, an iroh client whose token the keys reject is refused, not narrowed.
#[tokio::test]
async fn an_iroh_client_with_a_bad_token_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().keys(&signing_keys()).start().await;
    let (_endpoint, forger) = relay_node().await;
    let own = forger
        .publish(
            LiveLayout::default()
                .path(forger.id(), "cam")
                .expect("a path"),
            Audience::Granted,
        )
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

/// With a key file, a browser's token verifies against the keys the file holds now.
#[tokio::test]
async fn a_rotated_key_file_takes_effect_for_browsers() {
    let _ = tracing_subscriber::fmt::try_init();
    let old = signing_keys();
    let relay = TestRelay::shipped().keys(&old).start().await;
    let rotated = signing_keys();
    relay.rotate_keys(&rotated);

    // A browser that publishes `studio/<name>` with a token signed by `keys`.
    let publish = |keys: &KeySet, name: &str| {
        let browser = moq_tokio::origin::spawn();
        let route = browser
            .route(
                format!("studio/{name}").as_str(),
                origin::RouteOptions::default(),
            )
            .expect("broadcast");
        let mut url = relay.url();
        url.query_pairs_mut()
            .append_pair("jwt", &jwt(keys, claims(&["studio"], &[""])));
        let connection = noq_client().with_publisher(browser.consume()).connect(url);
        (browser, route, connection)
    };
    let (_browser, _route, connection) = publish(&rotated, "new");
    let _session = established(connection).await;
    routed(&relay.cluster.origin.consume(), "studio/new").await;

    let (_browser, _route, connection) = publish(&old, "old");
    // Held, since dropping the connection would close the session.
    let _old = tokio::time::timeout(TIMEOUT, connection.clone().into_future()).await;
    assert!(
        !routed_soon(&relay.cluster.origin, "studio/old").await,
        "a token of the rotated-out key was admitted"
    );
}

/// A key file change reaches iroh clients: live sessions whose token no longer verifies close, and new ones verify against the new keys.
#[tokio::test]
async fn a_rotated_key_file_takes_effect_for_iroh_clients() {
    let _ = tracing_subscriber::fmt::try_init();
    let old = signing_keys();
    let relay = TestRelay::shipped().keys(&old).start().await;
    let (_endpoint, holder) = relay_node().await;
    let _cam = publish_at(&holder, "tokens/cam");
    let mut updates = relay.cluster.origin.consume().announced();
    let link = attach_with_token(&holder, &relay, Some(jwt(&old, claims(&["tokens"], &[""]))));
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;

    // A key file written again with the same key keeps the session.
    relay.rotate_keys(&old);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(link.status().get(), RelayStatus::Connected);

    let rotated = signing_keys();
    relay.rotate_keys(&rotated);
    retracted(&mut updates, "tokens/cam").await;
    status_becomes(&link, RelayStatus::Refused(Refusal::Unauthorized)).await;

    let (_new_endpoint, new) = relay_node().await;
    let _fresh = publish_at(&new, "tokens/new");
    let _new_link = attach_with_token(
        &new,
        &relay,
        Some(jwt(&rotated, claims(&["tokens"], &[""]))),
    );
    routed(&relay.cluster.origin.consume(), "tokens/new").await;

    holder.shutdown().await;
    new.shutdown().await;
}

/// Dials `relay` as a browser that publishes `path` with `token`, and returns what holds the session.
///
/// The client's half of the handshake may complete before a refusal, so
/// check the relay's cluster for the broadcast.
async fn browser_publishing(relay: &TestRelay, path: &str, token: &str) -> Box<dyn std::any::Any> {
    let browser = moq_tokio::origin::spawn();
    let route = browser
        .route(path, origin::RouteOptions::default())
        .expect("broadcast");
    let mut url = relay.url();
    url.query_pairs_mut().append_pair("jwt", token);
    let connection = noq_client().with_publisher(browser.consume()).connect(url);
    let session = tokio::time::timeout(TIMEOUT, connection.into_future()).await;
    Box::new((browser, route, session))
}

/// Browsers and iroh clients read the key file alike: a single JWK rotated to a set, and a key replaced in place.
#[tokio::test]
async fn both_transports_read_the_key_file_alike() {
    let _ = tracing_subscriber::fmt::try_init();
    // A set selects a key by `kid`, so each key has one.
    let keyed = || {
        let key = Key::generate(Algorithm::HS256, Some(moq_auth::KeyId::random())).expect("a key");
        KeySet {
            keys: vec![Arc::new(key)],
        }
    };
    let first = Key::generate(Algorithm::HS256, Some(moq_auth::KeyId::random())).expect("a key");
    let file = NamedTempFile::new().expect("a temp file");
    first.to_file(file.path()).expect("writes a single JWK");
    let mut config = Config::default();
    config.auth.key = Some(file.path().to_owned());
    let relay = TestRelay::with_config(config).start().await;
    let first = KeySet {
        keys: vec![Arc::new(first)],
    };

    // The natural rotation: a set with the old key and a new one.
    let second = keyed();
    let both = KeySet {
        keys: first.keys.iter().chain(&second.keys).cloned().collect(),
    };
    both.to_file(file.path()).expect("writes the set");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let _browser = browser_publishing(
        &relay,
        "studio/set",
        &jwt(&second, claims(&["studio"], &[""])),
    )
    .await;
    routed(&relay.cluster.origin.consume(), "studio/set").await;
    let (_endpoint, client) = relay_node().await;
    let _cam = publish_at(&client, "studio/iroh");
    let _link = attach_with_token(
        &client,
        &relay,
        Some(jwt(&second, claims(&["studio"], &[""]))),
    );
    routed(&relay.cluster.origin.consume(), "studio/iroh").await;

    // A key replaced by one of the same size, with the old modification time.
    let modified = std::fs::metadata(file.path())
        .and_then(|meta| meta.modified())
        .expect("a time");
    let len = std::fs::metadata(file.path()).expect("metadata").len();
    let third = keyed();
    let replaced = KeySet {
        keys: first.keys.iter().chain(&third.keys).cloned().collect(),
    };
    replaced.to_file(file.path()).expect("writes the set");
    assert_eq!(
        std::fs::metadata(file.path()).expect("metadata").len(),
        len,
        "same size"
    );
    std::fs::File::options()
        .write(true)
        .open(file.path())
        .and_then(|file| file.set_modified(modified))
        .expect("sets the time");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let _removed = browser_publishing(
        &relay,
        "studio/removed",
        &jwt(&second, claims(&["studio"], &[""])),
    )
    .await;
    assert!(
        !routed_soon(&relay.cluster.origin, "studio/removed").await,
        "a browser verified against a removed key"
    );
    client.shutdown().await;
}

/// A key file that stops parsing refuses new tokens on both transports and keeps live sessions; one that is gone refuses all.
#[tokio::test]
async fn a_key_file_that_breaks_or_goes_refuses_new_tokens_alike() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;
    let file = relay
        .keys_file
        .as_ref()
        .expect("a key file")
        .path()
        .to_owned();
    let token = || jwt(&keys, claims(&["studio"], &[""]));
    let (_endpoint, live) = relay_node().await;
    let _live_cam = publish_at(&live, "studio/live");
    let live_link = attach_with_token(&live, &relay, Some(token()));
    routed(&relay.cluster.origin.consume(), "studio/live").await;

    // Emptied, as a rewrite in place leaves it for a moment.
    std::fs::write(&file, "").expect("empties the file");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let _browser = browser_publishing(&relay, "studio/browser", &token()).await;
    assert!(!routed_soon(&relay.cluster.origin, "studio/browser").await);
    let (_new_endpoint, new) = relay_node().await;
    let _new_cam = publish_at(&new, "studio/new");
    let new_link = attach_with_token(&new, &relay, Some(token()));
    status_becomes(&new_link, RelayStatus::Refused(Refusal::Unauthorized)).await;
    assert_eq!(live_link.status().get(), RelayStatus::Connected);
    // A decision made again meanwhile keeps the live session.
    relay.access().reauthorize_all();
    assert!(routed_soon(&relay.cluster.origin, "studio/live").await);

    // Removed: the live session closes too.
    let mut updates = relay.cluster.origin.consume().announced();
    std::fs::remove_file(&file).expect("removes the file");
    retracted(&mut updates, "studio/live").await;
    status_becomes(&live_link, RelayStatus::Refused(Refusal::Unauthorized)).await;
    let _gone = browser_publishing(&relay, "studio/gone", &token()).await;
    assert!(!routed_soon(&relay.cluster.origin, "studio/gone").await);
    live.shutdown().await;
    new.shutdown().await;
}

/// A live browser session loses its grant once the key file no longer verifies its token.
///
/// A file that does not parse keeps it, as it keeps an iroh client's. A file
/// rotated to other keys, or removed, ends it.
#[tokio::test]
async fn a_removed_or_rotated_key_file_ends_live_browser_sessions() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;
    let file = relay
        .keys_file
        .as_ref()
        .expect("a key file")
        .path()
        .to_owned();
    let token = || jwt(&keys, claims(&["studio"], &[""]));
    let mut updates = relay.cluster.origin.consume().announced();
    let _first = browser_publishing(&relay, "studio/first", &token()).await;
    routed(&relay.cluster.origin.consume(), "studio/first").await;

    std::fs::write(&file, "").expect("empties the file");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        routed_soon(&relay.cluster.origin, "studio/first").await,
        "a file that does not parse ended a live browser session"
    );

    relay.rotate_keys(&signing_keys());
    retracted(&mut updates, "studio/first").await;

    // The relay reads the file once a second.
    relay.rotate_keys(&keys);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let _second = browser_publishing(&relay, "studio/second", &token()).await;
    routed(&relay.cluster.origin.consume(), "studio/second").await;
    std::fs::remove_file(&file).expect("removes the file");
    retracted(&mut updates, "studio/second").await;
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
        .publish("tokens/cam", Audience::Granted)
        .expect("publish");
    let _cam = counter(cam.broadcast(), 0);
    let mut updates = relay.cluster.origin.consume().announced();
    let link = attach_with_token(&holder, &relay, Some(token));
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    // The redial presents the same expired token, which the relay refuses.
    retracted(&mut updates, "tokens/cam").await;
    assert!(!routed_soon(&relay.cluster.origin, "tokens/cam").await);
    status_becomes(&link, RelayStatus::Refused(Refusal::Expired)).await;

    holder.shutdown().await;
}

/// An iroh relay link presents the tokens set on it.
///
/// The redial after the first token expired therefore gets back in.
#[tokio::test]
async fn a_relay_link_presents_a_fresh_token_when_it_redials() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).start().await;

    let (_endpoint, holder) = relay_node().await;
    let cam = holder
        .publish("tokens/cam", Audience::Granted)
        .expect("publish");
    let _cam = counter(cam.broadcast(), 0);
    let mut updates = relay.cluster.origin.consume().announced();
    // The first token expires, so the relay closes the session.
    let first = jwt(
        &keys,
        expiring_at(
            claims(&["tokens"], &[""]),
            SystemTime::now() + Duration::from_secs(5),
        ),
    );
    let link = attach_with_token(&holder, &relay, Some(first));
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    let fresh = jwt(&keys, claims(&["tokens"], &[""]))
        .parse()
        .expect("not empty");
    link.tokens().set(vec![fresh]);
    retracted(&mut updates, "tokens/cam").await;
    // Back with the fresh token, which the relay verified on the redial.
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;

    holder.shutdown().await;
}

/// An https relay link presents the tokens set on it, so its route outlives the first token.
#[tokio::test]
async fn an_https_relay_link_presents_a_fresh_token() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).http().start().await;

    let (_endpoint, holder) = relay_node().await;
    let cam = holder
        .publish("tokens/cam", Audience::Granted)
        .expect("publish");
    let _cam = counter(cam.broadcast(), 0);
    let first = jwt(
        &keys,
        expiring_at(
            claims(&["tokens"], &[""]),
            SystemTime::now() + Duration::from_secs(5),
        ),
    );
    let link = connected(
        &holder,
        RelayConfig::new(relay.http_url()).with_token(first.parse().expect("not empty")),
    )
    .await;
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    let fresh = jwt(&keys, claims(&["tokens"], &[""]))
        .parse()
        .expect("not empty");
    link.tokens().set(vec![fresh]);
    // Past the first token's expiry, the relay still routes the broadcast.
    tokio::time::sleep(Duration::from_secs(6)).await;
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    assert_eq!(link.status().get(), RelayStatus::Connected);

    holder.shutdown().await;
}

/// An iroh relay link to a relay that is down at attach keeps redialing until the relay is up.
#[tokio::test]
async fn a_relay_link_waits_for_a_relay_that_is_down_at_attach() {
    let _ = tracing_subscriber::fmt::try_init();
    let secret_key = iroh::SecretKey::generate();
    let (_endpoint, holder) = relay_node().await;
    let cam = holder
        .publish(
            LiveLayout::default()
                .path(holder.id(), "cam")
                .expect("a path"),
            Audience::Granted,
        )
        .expect("publish");
    let _cam = counter(cam.broadcast(), 0);
    let link = holder
        .attach_relay(RelayConfig::iroh(secret_key.public()))
        .expect("attach");
    let mut status = link.status();
    step("the first dial fails", async {
        while status.get() != RelayStatus::Reconnecting {
            status.updated().await.expect("link gone");
        }
    })
    .await;

    let relay = TestRelay::shipped().secret_key(secret_key).start().await;
    step("the relay link connects once the relay is up", async {
        while status.get() != RelayStatus::Connected {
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
    status_becomes(&link, RelayStatus::Refused(Refusal::Unauthorized)).await;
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

/// With `--open-pulls` and a key, a browser pulls a ticket only with a token that reads the ticket's path.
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
    let _link = client.attach_relay(RelayConfig::new(url)).expect("attach");
    assert!(
        !routed_soon(&relay.cluster.origin, ticket.path().as_str()).await,
        "the relay pulled for an unverified token"
    );

    client.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// Returns the config of a relay with a public area: sessions without a token read and publish under `demo/`.
fn public_area() -> Config {
    let mut config = Config::default();
    config.auth.public.publish = vec!["demo".parse().expect("a prefix")];
    config.auth.public.subscribe = vec!["demo".parse().expect("a prefix")];
    config
}

/// Returns the config of a private relay that verifies the chains `principal` issued.
fn principal_config(principal: &iroh::SecretKey) -> Config {
    let mut config = Config::default();
    config.auth.rcan.principals = vec![principal.public()];
    config
}

/// Returns a capability that reads everything on the relay, as a membership does.
fn membership() -> MoqCapability {
    MoqCapability::new().with_subscribe(moq_net::Prefix::all())
}

/// Parses `prefix`, which must be valid.
fn prefix(prefix: &str) -> moq_net::Prefix {
    prefix.parse().expect("a prefix")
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
        .publish(
            LiveLayout::default().path(node.id(), name).expect("a path"),
            Audience::Granted,
        )
        .expect("publish");
    let path = publication.path().to_string();
    let counter = counter(publication.broadcast(), 0);
    (path, Box::new((publication, counter)))
}

/// Publishes a counter at `path` and returns what keeps it alive.
fn publish_at(node: &iroh_live::Node, path: &str) -> Box<dyn std::any::Any> {
    let publication = node.publish(path, Audience::Granted).expect("publish");
    let counter = counter(publication.broadcast(), 0);
    Box::new((publication, counter))
}

/// Waits until `link` reports `status`.
async fn status_becomes(link: &iroh_live_node::RelayLink, status: RelayStatus) {
    let mut watcher = link.status();
    step(
        &format!("the relay link never reported {status:?}"),
        async {
            while watcher.get() != status {
                watcher.updated().await.expect("link gone");
            }
        },
    )
    .await;
}

/// Reports whether `node` subscribes to `path` through its relays within two seconds.
async fn reads_soon(node: &iroh_live::Node, path: &str) -> bool {
    tokio::time::timeout(Duration::from_secs(2), node.subscribe(path, Reach::Relays))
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
    let _publisher_link = connected(&publisher, RelayConfig::iroh(relay.iroh_id)).await;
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
    let _viewer_link = connected(&viewer, RelayConfig::iroh(relay.iroh_id)).await;
    assert!(reads_soon(&viewer, "demo/stage").await);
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
    config.auth.own_paths = OwnPaths::Everyone;
    let relay = TestRelay::with_config(config).keys(&keys).start().await;

    let (_endpoint, client) = relay_node().await;
    let (own, _own) = publish_own(&client, "cam");
    let _elsewhere = publish_at(&client, "demo/cam");
    let _link = connected(&client, RelayConfig::iroh(relay.iroh_id)).await;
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
    assert!(reads_soon(&viewer, &own).await, "a member could not read");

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

/// A browser cannot present a chain: it has no key the relay could check it against.
#[tokio::test]
async fn a_browser_with_a_chain_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let mut config = principal_config(&team);
    config.auth.public.subscribe = vec!["demo".parse().expect("a prefix")];
    let relay = TestRelay::with_config(config).start().await;
    let browser = moq_tokio::origin::spawn();
    let _cam = browser
        .route("tokens/cam", origin::RouteOptions::default())
        .expect("broadcast");
    let capability = MoqCapability::new().with_publish(prefix("tokens"));
    let chain = delegated_chain(
        &team,
        iroh::SecretKey::generate().public(),
        capability,
        Duration::from_secs(600),
    );
    let mut url = relay.url();
    url.query_pairs_mut().append_pair("jwt", &chain);
    let connection = noq_client().with_publisher(browser.consume()).connect(url);
    let _session = tokio::time::timeout(TIMEOUT, connection.into_future()).await;
    assert!(!routed_soon(&relay.cluster.origin, "tokens/cam").await);
}

/// Returns the config of a private relay that takes a custom iroh policy, where clients publish at their own paths.
fn for_a_custom_policy() -> Config {
    let mut config = Config::default();
    config.auth.own_paths = OwnPaths::Everyone;
    config.auth.public.subscribe = vec!["demo".parse().expect("a prefix")];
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
    status_becomes(&alice_link, RelayStatus::Refused(Refusal::Unauthorized)).await;
    assert_eq!(bob_link.status().get(), RelayStatus::Connected);

    // A new policy decides the live sessions again by itself.
    access.set_iroh_policy(Closed).expect("a private relay");
    retracted(&mut updates, &bob_path).await;
    status_becomes(&bob_link, RelayStatus::Refused(Refusal::Unauthorized)).await;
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
    assert_eq!(link.status().get(), RelayStatus::Connected);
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
    status_becomes(&link, RelayStatus::Refused(Refusal::Expired)).await;
    client.shutdown().await;
}

/// A session with a token lasts at most `--max-session`, and the client gets back in with the same token.
///
/// The relay asks the client to reconnect, so the link never reports a refusal.
#[tokio::test]
async fn a_token_session_lasts_at_most_max_session() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let mut config = Config::default();
    config.auth.max_session = Duration::from_secs(2);
    let relay = TestRelay::with_config(config).keys(&keys).start().await;
    let (_endpoint, holder) = relay_node().await;
    let _cam = publish_at(&holder, "tokens/cam");
    let mut updates = relay.cluster.origin.consume().announced();
    let link = attach_with_token(
        &holder,
        &relay,
        Some(jwt(&keys, claims(&["tokens"], &[""]))),
    );
    let statuses = record_statuses(&link);
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    retracted(&mut updates, "tokens/cam").await;
    // The token still verifies, so the redial gets back in.
    routed(&relay.cluster.origin.consume(), "tokens/cam").await;
    status_becomes(&link, RelayStatus::Connected).await;
    let seen = statuses.seen();
    assert!(
        !seen
            .iter()
            .any(|status| matches!(status, RelayStatus::Refused(_))),
        "a session at its max-session bound looked like a refusal: {seen:?}"
    );
    holder.shutdown().await;
}

/// Every status a relay link reported, recorded while it lives.
struct Statuses {
    seen: Arc<std::sync::Mutex<Vec<RelayStatus>>>,
    _task: AbortOnDropHandle<()>,
}

impl Statuses {
    /// Returns the statuses recorded so far.
    fn seen(&self) -> Vec<RelayStatus> {
        self.seen.lock().expect("poisoned").clone()
    }
}

/// Starts recording every status `link` reports.
fn record_statuses(link: &iroh_live_node::RelayLink) -> Statuses {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut watcher = link.status();
    let record = seen.clone();
    let task = tokio::spawn(async move {
        loop {
            record.lock().expect("poisoned").push(watcher.get());
            if watcher.updated().await.is_err() {
                return;
            }
        }
    });
    Statuses {
        seen,
        _task: AbortOnDropHandle::new(task),
    }
}

/// Attaches `node` to `relay` at the ticket `name`, with `token` if set.
fn attach_at_ticket(
    node: &iroh_live::Node,
    relay: &TestRelay,
    name: &str,
    token: Option<String>,
) -> iroh_live_node::RelayLink {
    let url = format!("iroh://{}/{name}", relay.iroh_id)
        .parse()
        .expect("a valid URL");
    let mut config = RelayConfig::new(url);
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
        chain_holder.subscribe(name.clone(), Reach::Relays),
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
        authorization.grant.subscribe = Default::default();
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
    status_becomes(&link, RelayStatus::Refused(Refusal::Unauthorized)).await;
    assert!(
        !routed_soon(&relay.cluster.origin, &path).await,
        "the relay pulled for a session its policy lets read nothing"
    );

    client.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A ticket's session publishes only what the path it dialed allows, and reads only the mount.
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
    let forged = live_path(ticket.peer(), "forged");
    let _forged = publish_at(&client, &forged);
    let _foreign = publish_at(
        &client,
        &live_path(iroh::SecretKey::generate().public(), "cam"),
    );
    let token = jwt(&keys, claims(&["live"], &[&path]));
    let _link = attach_at_ticket(&client, &relay, &name, Some(token));
    let subscription = step(
        "subscribe through the ticket",
        client.subscribe(name.clone(), Reach::Relays),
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

/// With `--open-pulls` on a private relay, a session pulls only where the relay admits it to read.
#[tokio::test]
async fn open_pulls_on_a_private_relay_need_admission() {
    let _ = tracing_subscriber::fmt::try_init();
    let team = iroh::SecretKey::generate();
    let (publisher, broadcast, ticket) = start_publisher("guarded").await;
    let name = ticket.to_string();
    let path = ticket.path().to_string();

    // A public area outside `live/`: sessions without a token may not pull.
    let mut config = principal_config(&team);
    config.auth.public.subscribe = vec!["demo".parse().expect("a prefix")];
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
    config.auth.public.subscribe = vec![moq_net::Prefix::all()];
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
    config.auth.public.subscribe = vec!["demo".parse().expect("a prefix")];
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

/// Returns the ticket of `node`'s own broadcast `name`, read through `relay`.
fn relay_ticket(
    node: &iroh_live::Node,
    name: &str,
    relay: &TestRelay,
) -> iroh_live::BroadcastTicket {
    LiveLayout::default()
        .ticket(node.id(), name)
        .expect("a valid broadcast name")
        .with_relay(relay.iroh_id)
}

/// A viewer reads a broadcast the publisher pushed, through the relay its ticket names, without a pull.
#[tokio::test]
async fn a_ticket_viewer_reads_a_pushed_broadcast_without_a_pull() {
    let _ = tracing_subscriber::fmt::try_init();
    // The shipped open relay without --open-pulls, which pulls nothing.
    let relay = TestRelay::shipped().start().await;
    let (_publisher_endpoint, publisher) = relay_node().await;
    let (path, _published) = publish_own(&publisher, "pushed");
    let _push = connected(
        &publisher,
        RelayConfig::iroh(relay.iroh_id).with_consume(false),
    )
    .await;
    routed(&relay.cluster.origin.consume(), &path).await;

    let (_viewer_endpoint, viewer) = relay_node().await;
    let ticket = relay_ticket(&publisher, "pushed", &relay);
    let subscription = step("subscribe by ticket", viewer.subscribe_ticket(&ticket))
        .await
        .expect("the relay serves the pushed broadcast");
    subscribed(&subscription.broadcast()).await;
    assert!(
        !publisher
            .sessions()
            .get()
            .iter()
            .any(|session| session.peer() == viewer.id()),
        "the viewer dialed the publisher"
    );

    viewer.shutdown().await;
    publisher.shutdown().await;
}

/// A viewer presents the ticket's token to the ticket's relay, which pulls the broadcast for it.
#[tokio::test]
async fn a_ticket_viewer_presents_the_tickets_token() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("ticketed").await;
    let token = jwt(&keys, claims(&[], &[ticket.path().as_str()]));
    let ticket = ticket
        .with_relay(relay.iroh_id)
        .with_token(token.parse().expect("not empty"));
    // The ticket survives its string form, as a viewer gets it.
    let ticket: iroh_live::BroadcastTicket = ticket.to_string().parse().expect("a ticket");

    let (_endpoint, viewer) = relay_node().await;
    let subscription = step("subscribe by ticket", viewer.subscribe_ticket(&ticket))
        .await
        .expect("the relay admits the ticket's token");
    first_frame(&subscription.broadcast(), "catalog.json").await;

    // Dropping the subscription detaches its relay link, so the relay's pull ends.
    let name = subscription.path().to_string();
    drop(subscription);
    assert!(
        wait_for_broadcast(&pulled(&relay.cluster, &name), &name, false).await,
        "the ticket's relay link stayed"
    );

    viewer.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A ticket whose token the relay refuses, or that expired, ends the subscribe with an error that says so.
#[tokio::test]
async fn a_refused_ticket_token_fails_the_subscribe() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let relay = TestRelay::shipped().keys(&keys).open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("refused").await;
    let path = ticket.path().to_string();
    let ticket = ticket.with_relay(relay.iroh_id);

    let (_endpoint, viewer) = relay_node().await;
    let forged = ticket.clone().with_token(
        jwt(&signing_keys(), claims(&[], &[&path]))
            .parse()
            .expect("a token"),
    );
    let err = step("refused", viewer.subscribe_ticket(&forged))
        .await
        .expect_err("a token from other keys");
    assert!(
        matches!(
            err,
            Error::RelayRefused {
                refusal: Refusal::Unauthorized,
                ..
            }
        ),
        "{err}"
    );

    let past = SystemTime::now() - Duration::from_secs(60);
    let token = jwt(&keys, expiring_at(claims(&[], &[&path]), past));
    let expired = ticket.with_token(token.parse().expect("a token"));
    let err = step("expired", viewer.subscribe_ticket(&expired))
        .await
        .expect_err("an expired token");
    assert!(
        matches!(
            err,
            Error::RelayRefused {
                refusal: Refusal::Expired,
                ..
            }
        ),
        "{err}"
    );

    viewer.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// A ticket's relay is offered none of the viewer's publications, and brings in only the ticket.
#[tokio::test]
async fn a_ticket_viewer_only_receives_the_ticket_from_its_relay() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().start().await;
    let (_publisher_endpoint, publisher) = relay_node().await;
    let (path, _published) = publish_own(&publisher, "pushed");
    let _push = connected(
        &publisher,
        RelayConfig::iroh(relay.iroh_id).with_consume(false),
    )
    .await;
    routed(&relay.cluster.origin.consume(), &path).await;
    let _unrelated = relay
        .cluster
        .origin
        .route("demo/unrelated", origin::RouteOptions::default())
        .expect("a route");
    let friend = iroh::SecretKey::generate().public();
    let forged = live_path(friend, "cam");
    let _forged = relay
        .cluster
        .origin
        .route(forged.as_str(), origin::RouteOptions::default())
        .expect("a route");

    // The viewer publishes to every peer its grants admit, a relay included.
    let (_viewer_endpoint, viewer) = relay_node().await;
    let (own, _own) = publish_own(&viewer, "private");
    let ticket = relay_ticket(&publisher, "pushed", &relay);
    let subscription = step("subscribe by ticket", viewer.subscribe_ticket(&ticket))
        .await
        .expect("the relay serves the pushed broadcast");
    subscribed(&subscription.broadcast()).await;

    assert!(
        !routed_soon(&relay.cluster.origin, &own).await,
        "the viewer offered the ticket's relay its own publication"
    );
    let unrelated = tokio::time::timeout(
        Duration::from_secs(1),
        routed_broadcast(&viewer.origin(), "demo/unrelated"),
    )
    .await;
    assert!(
        !unrelated.is_ok_and(|routed| routed.is_ok()),
        "the ticket's relay fed the viewer's route table"
    );
    let direct = tokio::time::timeout(
        Duration::from_secs(2),
        viewer.subscribe(forged.as_str(), Reach::Direct(friend)),
    )
    .await;
    assert!(
        !direct.is_ok_and(|subscribed| subscribed.is_ok()),
        "the ticket's relay answered a direct subscribe to another peer's path"
    );
    let relayed = tokio::time::timeout(
        Duration::from_secs(2),
        viewer.subscribe("demo/nowhere", Reach::Relays),
    )
    .await;
    assert!(
        matches!(relayed, Ok(Err(Error::NoRoute { .. }))),
        "the ticket's relay counts as a relay of the node: {relayed:?}"
    );

    viewer.shutdown().await;
    publisher.shutdown().await;
}

/// A relay ticket resolves only through the relay it names, though another relay serves the same broadcast.
#[tokio::test]
async fn a_relay_ticket_resolves_only_through_its_relay() {
    let _ = tracing_subscriber::fmt::try_init();
    let keys = signing_keys();
    let named = TestRelay::shipped().keys(&keys).open_pulls().start().await;
    let other = TestRelay::shipped().open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("aliased").await;
    let path = ticket.path().to_string();
    let (_endpoint, viewer) = relay_node().await;
    let through_other = step(
        "subscribe through the other relay",
        viewer.subscribe_ticket(&ticket.clone().with_relay(other.iroh_id)),
    )
    .await
    .expect("the other relay pulls the ticket");
    first_frame(&through_other.broadcast(), "catalog.json").await;

    let forged = ticket.clone().with_relay(named.iroh_id).with_token(
        jwt(&signing_keys(), claims(&[], &[&path]))
            .parse()
            .expect("a token"),
    );
    let err = step("refused", viewer.subscribe_ticket(&forged))
        .await
        .expect_err("the other relay served a ticket that names the refusing one");
    assert!(matches!(err, Error::RelayRefused { .. }), "{err}");

    let valid = ticket
        .with_relay(named.iroh_id)
        .with_token(jwt(&keys, claims(&[], &[&path])).parse().expect("a token"));
    let through_named = step(
        "subscribe through the named relay",
        viewer.subscribe_ticket(&valid),
    )
    .await
    .expect("the named relay admits the ticket's token");
    first_frame(&through_named.broadcast(), "catalog.json").await;

    // Once the named relay is gone, the subscription ends rather than move to the other.
    named
        ._iroh_router
        .shutdown()
        .await
        .expect("router shutdown");
    step(
        "the subscription stayed on through another relay",
        through_named.closed(),
    )
    .await;
    first_frame(&through_other.broadcast(), "catalog.json").await;

    viewer.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// The relay refuses a session whose path is a ticket that holds a token.
#[tokio::test]
async fn a_ticket_with_a_token_in_the_path_is_refused() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().open_pulls().start().await;
    let (publisher, broadcast, ticket) = start_publisher("leaky").await;
    let leaky = ticket.with_token("a.signed.jwt".parse().expect("a token"));

    let (_endpoint, viewer) = relay_node().await;
    let url = format!("iroh://{}/{leaky}", relay.iroh_id)
        .parse()
        .expect("a valid URL");
    let link = viewer.attach_relay(RelayConfig::new(url)).expect("attach");
    status_becomes(&link, RelayStatus::Refused(Refusal::Unauthorized)).await;
    assert!(!routed_soon(&relay.cluster.origin, leaky.path().as_str()).await);

    viewer.shutdown().await;
    drop(broadcast);
    publisher.shutdown().await;
}

/// The counter values a viewer read, in order.
type Readings = Arc<std::sync::Mutex<Vec<u64>>>;

/// Reads the counter at `subscription`'s path for as long as the subscription lives.
///
/// Reads the broadcast that serves the path, and moves to the next one as
/// soon as the subscription does, as a player that follows the subscription
/// does.
fn read_counter(subscription: iroh_live_node::Subscription) -> (Readings, AbortOnDropHandle<()>) {
    let readings = Readings::default();
    let log = readings.clone();
    let task = tokio::spawn(async move {
        loop {
            let broadcast = subscription.broadcast();
            let identity = broadcast.info().identity.clone();
            let read = async {
                loop {
                    if let Ok(track) = broadcast.track("data")
                        && let Ok(Ok(mut reader)) =
                            tokio::time::timeout(Duration::from_secs(2), track.subscribe(None))
                                .await
                    {
                        while let Ok(Some(mut group)) = reader.recv_group().await {
                            while let Ok(Some(frame)) = group.read_frame().await {
                                let bytes: [u8; 8] = frame.payload[..].try_into().expect("a u64");
                                log.lock()
                                    .expect("poisoned")
                                    .push(u64::from_be_bytes(bytes));
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            let moved = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let now = subscription.broadcast();
                    if now.info().identity != identity
                        || (broadcast.is_closed() && !now.is_closed())
                    {
                        return;
                    }
                }
            };
            tokio::select! {
                _ = subscription.closed() => {
                    info!("the subscription closed");
                    return;
                }
                () = moved => info!("the subscription moved to another broadcast"),
                () = read => {}
            }
        }
    });
    (readings, AbortOnDropHandle::new(task))
}

/// Waits until the viewer reads a value that `wanted` accepts, after its first `skip` readings.
async fn reads(readings: &Readings, skip: usize, wanted: impl Fn(u64) -> bool, what: &str) {
    step(what, async {
        while !readings
            .lock()
            .expect("poisoned")
            .iter()
            .skip(skip)
            .any(|value| wanted(*value))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// Returns how many values the viewer has read.
fn read_count(readings: &Readings) -> usize {
    readings.lock().expect("poisoned").len()
}

/// A device that publishes with a chain a principal minted for it, as `irl rcan mint --to` does.
struct Source {
    node: iroh_live::Node,
    _endpoint: iroh::Endpoint,
    _link: iroh_live_node::RelayLink,
}

impl Source {
    /// Binds a device and attaches it to `relay` with a chain that publishes under `channel`.
    async fn attach(relay: &TestRelay, studio: &iroh::SecretKey) -> Self {
        let (endpoint, node) = relay_node().await;
        // What `irl rcan mint --to <device> --publish channel` issues.
        let chain = Chain::issue(
            studio.as_signing_key(),
            node.id().as_verifying_key(),
            &MoqCapability::new().with_publish(prefix("channel")),
            SystemTime::now() + Duration::from_secs(600),
        )
        .to_token();
        let link = attach_with_token(&node, relay, Some(chain));
        status_becomes(&link, RelayStatus::Connected).await;
        Self {
            node,
            _endpoint: endpoint,
            _link: link,
        }
    }

    /// Publishes the counter from `first` at `path`, until the returned value drops.
    fn go_live(&self, path: &str, first: u64) -> Box<dyn std::any::Any> {
        let publication = self
            .node
            .publish(path, Audience::Granted)
            .expect("publish")
            .unpublish_on_drop();
        let counter = counter(publication.broadcast(), first);
        Box::new((publication, counter))
    }

    /// Publishes a test pattern of `width` by `height` at `path`, until the returned value drops.
    fn go_live_video(&self, path: &str, width: u32, height: u32) -> Box<dyn std::any::Any> {
        let (publication, broadcast) = self
            .node
            .publish_with(path, Audience::Granted, |producer| {
                iroh_live::media::LocalBroadcast::try_from(producer.clone())
            })
            .expect("publish");
        let source = VideoSource::test_pattern(
            video::Size::new(width, height),
            video::FrameRate::new(30, 1).expect("a valid rate"),
        )
        .expect("the pattern thread starts");
        broadcast
            .set_video(source, VideoEncoding::single(VideoRendition::new("video")))
            .expect("set video");
        Box::new((publication.unpublish_on_drop(), broadcast))
    }
}

/// Sources with minted chains take turns at one path, and a viewer without a token follows each handover.
///
/// The source that goes live last takes the path over, while the one before
/// it is still live, and the viewer's subscription moves to it. When it
/// stops, the path goes back to the source that is still live. The
/// subscription stays open across the turns.
#[tokio::test]
async fn sources_take_turns_at_one_path() {
    const B: u64 = 1_000_000;
    const B_AGAIN: u64 = 2_000_000;
    let _ = tracing_subscriber::fmt::try_init();
    let studio = iroh::SecretKey::generate();
    let mut config = principal_config(&studio);
    config.auth.public.subscribe = vec![prefix("channel")];
    let relay = TestRelay::with_config(config).start().await;
    let a = Source::attach(&relay, &studio).await;
    let b = Source::attach(&relay, &studio).await;

    let on_air = a.go_live("channel/main", 0);
    routed(&relay.cluster.origin.consume(), "channel/main").await;
    let (_viewer_endpoint, viewer) = relay_node().await;
    let _viewer_link = connected(&viewer, RelayConfig::iroh(relay.iroh_id)).await;
    let subscription = step(
        "subscribe timeout",
        viewer.subscribe("channel/main", Reach::Relays),
    )
    .await
    .expect("a viewer without a token reads channel/");
    let (readings, _reader) = read_counter(subscription.clone());
    reads(&readings, 0, |_| true, "the viewer never read A").await;

    let joined = b.go_live("channel/main", B);
    reads(
        &readings,
        0,
        |v| v >= B,
        "the viewer never moved to B, which joined last",
    )
    .await;
    let seen = read_count(&readings);
    drop(joined);
    reads(
        &readings,
        seen,
        |v| v < B,
        "the viewer never went back to A, still live",
    )
    .await;

    // A handover: the next source goes live, then the one on air stops.
    let _joined = b.go_live("channel/main", B_AGAIN);
    reads(
        &readings,
        0,
        |v| v >= B_AGAIN,
        "the viewer never moved to B again",
    )
    .await;
    drop(on_air);
    // Long past the moment the subscription asks the table again after an
    // end, so a subscription that ended at the handover has done so.
    assert!(
        tokio::time::timeout(Duration::from_secs(1), subscription.closed())
            .await
            .is_err(),
        "the subscription ended at a handover"
    );
    let seen = read_count(&readings);
    reads(
        &readings,
        seen,
        |v| v >= B_AGAIN,
        "the viewer left B when A stopped",
    )
    .await;

    viewer.shutdown().await;
    a.node.shutdown().await;
    b.node.shutdown().await;
}

/// A viewer that keeps its subscription open plays the next source after a gap.
///
/// The gap is longer than a remote broadcast waits for a change of route, so
/// without [`keep_open`](iroh_live_node::Subscription::keep_open) both the
/// subscription and its remote broadcast would close in it.
#[tokio::test]
async fn a_viewer_kept_open_plays_the_next_source_after_a_gap() {
    const GAP: Duration = Duration::from_secs(4);
    let _ = tracing_subscriber::fmt::try_init();
    let studio = iroh::SecretKey::generate();
    let mut config = principal_config(&studio);
    config.auth.public.subscribe = vec![prefix("channel")];
    let relay = TestRelay::with_config(config).start().await;
    let a = Source::attach(&relay, &studio).await;
    let b = Source::attach(&relay, &studio).await;

    let on_air = a.go_live_video("channel/main", 320, 240);
    routed(&relay.cluster.origin.consume(), "channel/main").await;
    let (_viewer_endpoint, viewer) = relay_node().await;
    let _viewer_link = connected(&viewer, RelayConfig::iroh(relay.iroh_id)).await;
    let subscription = step(
        "subscribe timeout",
        viewer.subscribe("channel/main", Reach::Relays),
    )
    .await
    .expect("a viewer without a token reads channel/")
    .keep_open();
    let remote = subscription.remote_broadcast();
    let player = remote.play(PlayerConfig::default()).expect("play");
    let mut frames = player.video_frames();
    let frame = step("no frame from A", frames.next())
        .await
        .expect("the frames ended");
    assert_eq!(frame.size().width, 320);

    drop(on_air);
    assert!(
        tokio::time::timeout(GAP, subscription.closed())
            .await
            .is_err(),
        "the subscription closed in the gap"
    );
    assert!(
        !remote.is_closed(),
        "the remote broadcast closed in the gap"
    );
    // Frames decoded before the gap are not B's.
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(100), frames.next()).await {}

    let _on_air = b.go_live_video("channel/main", 160, 120);
    let frame = step("no frame from B after the gap", frames.next())
        .await
        .expect("the frames ended");
    assert_eq!(frame.size().width, 160, "the frame is not B's");

    drop((player, remote, subscription));
    viewer.shutdown().await;
    a.node.shutdown().await;
    b.node.shutdown().await;
}

/// A subscription kept open through a gap, and its remote broadcast, close once the viewer's node shuts down.
#[tokio::test]
async fn a_viewer_kept_open_closes_when_its_node_shuts_down() {
    let _ = tracing_subscriber::fmt::try_init();
    let studio = iroh::SecretKey::generate();
    let mut config = principal_config(&studio);
    config.auth.public.subscribe = vec![prefix("channel")];
    let relay = TestRelay::with_config(config).start().await;
    let a = Source::attach(&relay, &studio).await;

    let on_air = a.go_live("channel/main", 0);
    routed(&relay.cluster.origin.consume(), "channel/main").await;
    let (_viewer_endpoint, viewer) = relay_node().await;
    let _viewer_link = connected(&viewer, RelayConfig::iroh(relay.iroh_id)).await;
    let subscription = step(
        "subscribe timeout",
        viewer.subscribe("channel/main", Reach::Relays),
    )
    .await
    .expect("a viewer without a token reads channel/")
    .keep_open();
    assert!(subscription.keeps_open());
    let remote = subscription.remote_broadcast();

    drop(on_air);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), subscription.closed())
            .await
            .is_err(),
        "the subscription closed in the gap"
    );
    viewer.shutdown().await;
    step("the subscription stayed open", subscription.closed()).await;
    assert!(
        !subscription.keeps_open(),
        "a closed subscription keeps open"
    );
    step("the remote broadcast stayed open", remote.closed()).await;
    a.node.shutdown().await;
}

/// Over WebTransport and HTTP too, the relay refuses a session whose path is a ticket that holds a token.
#[tokio::test]
async fn a_ticket_with_a_token_in_the_path_is_refused_on_every_transport() {
    let _ = tracing_subscriber::fmt::try_init();
    let relay = TestRelay::shipped().open_pulls().http().start().await;
    let (publisher, broadcast, ticket) = start_publisher("leaky").await;
    let leaky = ticket.with_token("a.signed.jwt".parse().expect("a token"));
    let name = leaky.to_string();

    let _browser = browser_at(&relay, &name, None).await;
    assert!(
        !routed_soon(&relay.cluster.origin, leaky.path().as_str()).await,
        "a browser pulled a ticket with a token in its path"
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
    drop(broadcast);
    publisher.shutdown().await;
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
    config.auth.public.publish = vec!["demo".parse().expect("a prefix")];
    config.auth.public.subscribe = vec!["demo".parse().expect("a prefix")];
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
    status_becomes(&link, RelayStatus::Refused(Refusal::Unauthorized)).await;
    assert!(!routed_soon(&relay.cluster.origin, "demo/forged").await);
    anonymous.shutdown().await;
    client.shutdown().await;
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
    status_becomes(&stolen, RelayStatus::Refused(Refusal::Unauthorized)).await;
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
        RelayConfig::iroh(relay.iroh_id).with_consume(false),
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
    let link = viewer.attach_relay(RelayConfig::new(url)).expect("attach");
    status_becomes(&link, RelayStatus::Refused(Refusal::Unauthorized)).await;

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
/// moq-lite-06, which iroh peers negotiate, has no SETUP token, so a token
/// rides the setup path's query. Returns whether the relay still serves the
/// session after a second.
async fn admits_query(relay: &TestRelay, query: &str) -> bool {
    let endpoint = endpoint().await;
    let transport = moq_transport_iroh::Transport::connect(&endpoint, relay.iroh_id)
        .await
        .expect("dials the relay");
    let url = format!("moqt://iroh/?{query}").parse().expect("a URL");
    let connected = moq_net::Client::new()
        .with_url(url)
        .connect(moq_net::time::Instant::now(), transport)
        .await;
    let Ok((session, driver)) = connected else {
        return false;
    };
    let _driver = AbortOnDropHandle::new(tokio::spawn(async move {
        moq_net::time::run(driver).await;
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
