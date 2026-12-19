//! Shared harness for the relay tests: a relay to test against, clients of both kinds, and JWTs.

#![allow(
    dead_code,
    unused_imports,
    reason = "each test file uses a subset of the harness"
)]
#![allow(
    clippy::mod_module_files,
    reason = "a `tests/common.rs` would become a test binary of its own"
)]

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
    Audience, Error, LinkKind, MediaRelayConfig, MediaRelayStatus, PeerArea, PeerAreas, Refusal,
    test_util::{TIMEOUT, TestNode, announcement, endpoint, lookup, retracted, step},
};
use iroh_live_relay::{
    Access, Config, OwnPathsFor, Relay, ShutdownTrigger,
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
pub(crate) struct TestRelay {
    /// Runs moq-relay: its listener, cluster and sessions.
    pub(crate) relay_task: AbortOnDropHandle<()>,
    /// Drains an iroh-live relay.
    pub(crate) trigger: Option<ShutdownTrigger>,
    /// Accepts iroh clients.
    pub(crate) _iroh_router: iroh::protocol::Router,
    pub(crate) cluster: Cluster,
    pub(crate) noq_addr: std::net::SocketAddr,
    pub(crate) iroh_id: iroh::EndpointId,
    /// The file the relay reads its JWT keys from, if it verifies JWTs.
    pub(crate) keys_file: Option<NamedTempFile>,
    /// The access state of an iroh-live relay, `None` for one that admits anyone.
    pub(crate) access: Option<Access>,
}

/// The settings a [`TestRelay`] starts with.
///
/// [`TestRelay::open`], [`TestRelay::shipped`] and [`TestRelay::with_config`]
/// create one, and [`start`](Self::start) binds the relay.
pub(crate) struct TestRelayBuilder {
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
    pub(crate) fn open() -> TestRelayBuilder {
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
    pub(crate) fn shipped() -> TestRelayBuilder {
        let mut config = Config::default();
        config.auth.open = true;
        Self::with_config(config)
    }

    /// Returns a builder for a relay that decides sessions as `iroh_live_relay::run` does with `config`.
    pub(crate) fn with_config(config: Config) -> TestRelayBuilder {
        TestRelayBuilder {
            config: Some(config),
            ..Self::open()
        }
    }

    /// Returns the access state of an iroh-live relay.
    pub(crate) fn access(&self) -> &Access {
        self.access.as_ref().expect("an iroh-live relay")
    }

    /// Starts the drain of an iroh-live relay, as SIGINT does.
    pub(crate) fn drain(&self) {
        self.trigger.as_ref().expect("an iroh-live relay").start();
    }

    /// Waits for the relay to stop after a drain, and returns how long that took from `since`.
    pub(crate) async fn stopped(self, since: std::time::Instant) -> Duration {
        step("the relay to stop", self.relay_task)
            .await
            .expect("the relay drains cleanly");
        since.elapsed()
    }

    /// Replaces the keys in the relay's key file, as an operator rotating them would.
    pub(crate) fn rotate_keys(&self, keys: &KeySet) {
        let file = self.keys_file.as_ref().expect("a relay with keys");
        keys.to_file(file.path()).expect("writes the keys");
    }

    /// Returns the WebTransport URL a browser would dial.
    pub(crate) fn url(&self) -> url::Url {
        format!("https://localhost:{}", self.noq_addr.port())
            .parse()
            .expect("valid url")
    }
}

impl TestRelayBuilder {
    /// Verifies JWTs with `keys`, as `--auth-key` with a file of them does, in place of `--auth-open`.
    pub(crate) fn keys(mut self, keys: &KeySet) -> Self {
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

    /// Pulls the ticket a session names in its path, as `--auth-open-pulls` does.
    pub(crate) fn open_pulls(mut self) -> Self {
        self.iroh_live_config().auth.open_pulls = true;
        self
    }

    /// Bounds how long a session stays after its GOAWAY, as `--drain-timeout` does.
    pub(crate) fn drain_timeout(mut self, timeout: Duration) -> Self {
        self.iroh_live_config().drain_timeout = timeout;
        self
    }

    /// Bounds a session admitted with a token, as `--max-session` does.
    pub(crate) fn max_session(mut self, max_session: Duration) -> Self {
        self.iroh_live_config().auth.max_session = max_session;
        self
    }

    /// Binds QUIC and the web listener to one free port, which serves HTTP.
    pub(crate) fn http(mut self) -> Self {
        self.http = true;
        self
    }

    /// Binds the relay's iroh endpoint with `secret_key`.
    pub(crate) fn secret_key(mut self, secret_key: iroh::SecretKey) -> Self {
        self.secret_key = Some(secret_key);
        self
    }

    /// Returns the config of the iroh-live relay this builds.
    pub(crate) fn iroh_live_config(&mut self) -> &mut Config {
        self.config
            .as_mut()
            .expect("an iroh-live relay, not an open moq-relay")
    }

    /// Starts the relay.
    pub(crate) async fn start(self) -> TestRelay {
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
        let trigger = relay.shutdown_trigger();
        let relay_task = AbortOnDropHandle::new(tokio::spawn(async move {
            relay.run().await.expect("relay failed");
        }));
        TestRelay {
            relay_task,
            _iroh_router: iroh_router,
            cluster,
            noq_addr,
            iroh_id,
            trigger: Some(trigger),
            keys_file: self.keys_file,
            access: Some(access),
        }
    }
}

/// Starts a moq-relay on `bind` that lets anyone publish anywhere, with iroh clients on `endpoint`.
///
/// With `http`, it also serves its certificate's fingerprint on `bind`.
pub(crate) async fn start_open(
    endpoint: iroh::Endpoint,
    bind: std::net::SocketAddr,
    http: bool,
) -> TestRelay {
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
    let router = iroh::protocol::Router::builder(endpoint)
        .accept(moq_transport_iroh::ALPN, OpenSessions(cluster.clone()));
    let ready = relay.ready();
    let relay_task = AbortOnDropHandle::new(tokio::spawn(async move {
        relay.run().await.expect("relay failed");
    }));
    ready.wait().await.expect("relay ready");
    TestRelay {
        relay_task,
        _iroh_router: router.spawn(),
        cluster,
        noq_addr,
        iroh_id,
        trigger: None,
        keys_file: None,
        access: None,
    }
}

/// Returns the info of a track on the millisecond scale, which the relay ages groups on.
pub(crate) fn timed() -> moq_net::track::Info {
    moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Returns the current time, for a frame of a [`timed`] track.
pub(crate) fn now() -> moq_net::Timestamp {
    moq_net::Timestamp::from(moq_net::clock::Instant::now())
}

/// Returns a port that is free for both UDP and TCP right now.
///
/// The relay's QUIC listener and its web listener share the port, since an
/// `http://` client fetches the fingerprint from the port it dials.
pub(crate) fn free_port() -> u16 {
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
pub(crate) struct OpenSessions(#[debug(skip)] Cluster);

impl iroh::protocol::ProtocolHandler for OpenSessions {
    async fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        let transport =
            moq_transport_iroh::Transport::new(connection).map_err(AcceptError::from_err)?;
        let handshake = moq_net::Server::new()
            .handshake(moq_net::clock::Instant::now(), transport)
            .await
            .map_err(AcceptError::from_err)?;
        let (_session, driver) = handshake
            .with_publisher(self.0.origin.consume())
            .with_subscriber(self.0.origin.clone())
            .ok()
            .await
            .map_err(AcceptError::from_err)?;
        let err = moq_net::clock::run(driver).await;
        debug!(error = %err, "iroh session ended");
        Ok(())
    }
}

/// Builds a noq client that trusts the relay's self-signed certificate.
pub(crate) fn noq_client() -> moq_tokio::Client {
    // A moq-lite-07 client never sends a broadcast outside its grant. The tests
    // publish some on purpose to see the relay refuse them, so they dial
    // moq-lite-06, which the relay still serves for clients outside iroh.
    noq_client_on("moq-lite-06")
}

/// Builds a noq client on `version` that trusts the relay's self-signed certificate.
pub(crate) fn noq_client_on(version: &str) -> moq_tokio::Client {
    let mut connect = moq_tokio::connect::Config::default();
    connect.tls.insecure = Some(true);
    connect.version = vec![version.parse().expect("a known version")];
    connect
        .init(moq_tokio::quic::Config::default())
        .expect("init client")
        .with_reconnect(false)
}

/// Waits for a dialed connection to complete its MoQ handshake.
pub(crate) async fn established(connection: moq_tokio::Connecting) -> moq_tokio::Connection {
    step("connect timeout", connection.into_future())
        .await
        .expect("connect")
}

/// Resolves the broadcast an origin serves at `path`, once it has a route.
pub(crate) async fn routed_broadcast(
    consumer: &origin::Consumer,
    path: &str,
) -> Result<moq_net::broadcast::Consumer, moq_net::Error> {
    consumer
        .follow(path, None)?
        .available()
        .await?
        .ok_or(moq_net::Error::Closed)
}

/// Returns the default pull limits with a linger of [`PULL_LINGER`].
pub(crate) fn lingering() -> Limits {
    let mut limits = Limits::default();
    limits.linger = PULL_LINGER;
    limits
}

/// How long an unwatched pull lingers in these tests.
pub(crate) const PULL_LINGER: Duration = Duration::from_millis(200);

/// Returns the peer areas of a relay with the default config: `live/{peer}` and `rooms/{group}/{peer}`.
pub(crate) fn peer_areas() -> PeerAreas {
    iroh_live_relay::AuthConfig::default()
        .peer_areas()
        .expect("the default peer areas are valid")
}

/// Returns the pulls of a relay with the default peer areas, which dial from `endpoint` into `cluster` and linger for [`PULL_LINGER`].
pub(crate) fn pulls(endpoint: iroh::Endpoint, cluster: &Cluster) -> Pulls {
    Pulls::new(endpoint, cluster.clone(), peer_areas())
        .expect("the default peer areas are valid")
        .with_limits(lingering())
}

/// Binds a node for the relay-link tests.
///
/// It only dials. Mount it with [`serve`] to accept sessions.
pub(crate) async fn relay_node() -> (iroh::Endpoint, iroh_live::Node) {
    let endpoint = endpoint().await;
    let node = iroh_live::Node::new(endpoint.clone(), iroh_live::NodeConfig::default());
    (endpoint, node)
}

/// Writes a counter from `first` every few milliseconds into the track `data` of `broadcast`.
pub(crate) fn counter(
    broadcast: &moq_net::broadcast::Producer,
    first: u64,
) -> AbortOnDropHandle<()> {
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
pub(crate) async fn routed(origin: &origin::Consumer, path: &str) {
    tokio::time::timeout(TIMEOUT, routed_broadcast(origin, path))
        .await
        .unwrap_or_else(|_| panic!("{path} was never routed"))
        .expect("the origin closed");
}

/// Reports whether `origin` routes `path` within a second.
pub(crate) async fn routed_soon(origin: &origin::Producer, path: &str) -> bool {
    tokio::time::timeout(
        Duration::from_secs(1),
        routed_broadcast(&origin.consume(), path),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .is_some()
}

/// Returns a key set of one fresh signing key.
pub(crate) fn signing_keys() -> KeySet {
    let key = Key::generate(Algorithm::HS256, None).expect("a key");
    KeySet::new([Arc::new(key)]).expect("distinct key ids")
}

/// Returns claims that publish under `publish`, read under `subscribe`, and expire in an hour.
///
/// An empty prefix covers every path. A private relay refuses tokens that
/// never expire.
pub(crate) fn claims(publish: &[&str], subscribe: &[&str]) -> Claims {
    let claims = Claims::default()
        .with_publish(publish.iter().map(|path| prefix(path)))
        .with_subscribe(subscribe.iter().map(|path| prefix(path)));
    expiring_at(claims, SystemTime::now() + Duration::from_secs(3600))
}

/// Returns `claims` with their expiry set to `at`.
pub(crate) fn expiring_at(mut claims: Claims, at: SystemTime) -> Claims {
    claims.expires = Some(at.try_into().expect("after 1970"));
    claims
}

/// Signs `claims` with `keys` into a JWT.
pub(crate) fn jwt(keys: &KeySet, claims: Claims) -> String {
    keys.sign(&claims).expect("signed")
}

/// Attaches `node` to `relay` with `token`.
pub(crate) fn attach_with_token(
    node: &iroh_live::Node,
    relay: &TestRelay,
    token: Option<String>,
) -> iroh_live_node::MediaRelayLink {
    let mut config = MediaRelayConfig::iroh(relay.iroh_id);
    if let Some(token) = token {
        config = config.with_token(token.parse().expect("not empty"));
    }
    node.attach_relay(config).expect("attach")
}

/// Dials `relay` as a browser that publishes `path` with `token`, and returns what holds the session.
///
/// The client's half of the handshake may complete before a refusal, so
/// check the relay's cluster for the broadcast.
pub(crate) async fn browser_publishing(
    relay: &TestRelay,
    path: &str,
    token: &str,
) -> Box<dyn std::any::Any> {
    browser_publishing_each(relay, &[path], token).await
}

/// Dials `relay` as a browser that publishes each of `paths` over one session with `token`, and returns what holds the session.
pub(crate) async fn browser_publishing_each(
    relay: &TestRelay,
    paths: &[&str],
    token: &str,
) -> Box<dyn std::any::Any> {
    browser_publishing_at(relay, "", paths, token).await
}

/// Dials `relay` at `root` as a browser that publishes each of `paths` beneath it with `token`, and returns what holds the session.
pub(crate) async fn browser_publishing_at(
    relay: &TestRelay,
    root: &str,
    paths: &[&str],
    token: &str,
) -> Box<dyn std::any::Any> {
    let browser = moq_tokio::origin::spawn();
    let routes: Vec<_> = paths
        .iter()
        .map(|path| {
            browser
                .route(*path, origin::RouteOptions::default())
                .expect("broadcast")
        })
        .collect();
    let mut url = relay.url();
    url.set_path(root);
    url.query_pairs_mut().append_pair("jwt", token);
    let connection = noq_client().with_publisher(browser.consume()).connect(url);
    let session = tokio::time::timeout(TIMEOUT, connection.into_future()).await;
    Box::new((browser, routes, session))
}

/// Returns the config of a relay with a public area: sessions without a token read and publish under `demo/`.
pub(crate) fn public_area() -> Config {
    let mut config = Config::default();
    config.auth.public_publish = vec!["demo".parse().expect("a prefix")];
    config.auth.public_subscribe = vec!["demo".parse().expect("a prefix")];
    config
}

/// Returns the config of a private relay that verifies the chains `principal` issued.
pub(crate) fn principal_config(principal: &iroh::SecretKey) -> Config {
    let mut config = Config::default();
    config.auth.rcan_principals = vec![principal.public()];
    config
}

/// Parses `prefix`, which must be valid.
pub(crate) fn prefix(prefix: &str) -> moq_net::Prefix {
    prefix.parse().expect("a prefix")
}

/// Publishes a counter at `path` and returns what keeps it alive.
pub(crate) fn publish_at(node: &iroh_live::Node, path: &str) -> Box<dyn std::any::Any> {
    let publication = node
        .publish_at(path)
        .build::<moq_net::broadcast::Producer>()
        .expect("publish");
    let counter = counter(publication.broadcast(), 0);
    Box::new((publication, counter))
}

/// Publishes a counter at `node`'s own path `live/<id>/<name>`, and returns the path and what keeps it alive.
pub(crate) fn publish_own(node: &iroh_live::Node, name: &str) -> (String, Box<dyn std::any::Any>) {
    let path = PeerArea::default()
        .path_for(node.id(), name)
        .expect("a path")
        .to_string();
    let publication = publish_at(node, &path);
    (path, publication)
}

/// Publishes a generated video broadcast as `name` on `node`.
///
/// The broadcast stays published while the returned publication lives.
pub(crate) fn publish_video(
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

/// Starts an iroh publisher with a video broadcast, and returns a ticket to it.
pub(crate) async fn start_publisher(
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

/// Waits until `link` reports `status`.
pub(crate) async fn status_becomes(
    link: &iroh_live_node::MediaRelayLink,
    status: MediaRelayStatus,
) {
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

/// Every status a relay link reported, recorded while it lives.
pub(crate) struct Statuses {
    seen: Arc<std::sync::Mutex<Vec<MediaRelayStatus>>>,
    _task: AbortOnDropHandle<()>,
}

impl Statuses {
    /// Returns the statuses recorded so far.
    pub(crate) fn seen(&self) -> Vec<MediaRelayStatus> {
        self.seen.lock().expect("poisoned").clone()
    }
}

/// Starts recording every status `link` reports.
pub(crate) fn record_statuses(link: &iroh_live_node::MediaRelayLink) -> Statuses {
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

/// Returns a cluster with a running driver, and nothing else.
pub(crate) fn cluster() -> (moq_relay::cluster::Cluster, AbortOnDropHandle<()>) {
    let (cluster, driver) =
        moq_relay::cluster::Cluster::new(moq_relay::cluster::Options::new(Default::default()))
            .expect("init cluster");
    let task = tokio::spawn(async move {
        driver.run().await.ok();
    });
    (cluster, AbortOnDropHandle::new(task))
}
