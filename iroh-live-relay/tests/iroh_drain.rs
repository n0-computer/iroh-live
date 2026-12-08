//! iroh clients' sessions drain with moq-relay's own, with a GOAWAY.

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use iroh_live::layout::LiveLayout;
use iroh_live_node::{
    RelayConfig, RelayStatus,
    test_util::{endpoint, step},
};
use iroh_live_relay::{Config, Relay, ShutdownTrigger};
use moq_auth::{Algorithm, Claims, Key, KeySet};
use n0_watcher::Watcher;
use tokio::task::JoinHandle;

/// A relay running in a task, drained with its trigger.
struct Running {
    relay_id: iroh::EndpointId,
    cluster: moq_relay::cluster::Cluster,
    trigger: ShutdownTrigger,
    running: JoinHandle<Result<(), iroh_live_relay::Error>>,
    router: iroh::protocol::Router,
    /// The JWT key file of a private relay.
    keys_file: Option<tempfile::NamedTempFile>,
}

impl Running {
    /// Starts an open relay.
    async fn open() -> Self {
        let mut config = Config::default();
        config.auth.open = true;
        Self::start(config, None).await
    }

    /// Starts a private relay that verifies JWTs with `keys`, with `--max-session` at `max_session`.
    async fn private(keys: &KeySet, max_session: Duration) -> Self {
        let file = tempfile::Builder::new()
            .suffix(".json")
            .tempfile()
            .expect("a temp file");
        keys.to_file(file.path()).expect("writes the keys");
        let mut config = Config::default();
        config.auth.key = Some(file.path().to_owned());
        config.auth.max_session = max_session;
        Self::start(config, Some(file)).await
    }

    async fn start(mut config: Config, keys_file: Option<tempfile::NamedTempFile>) -> Self {
        config.bind = "127.0.0.1:0".parse().expect("an address");
        let relay_endpoint = endpoint().await;
        let relay = Relay::bind(config, relay_endpoint.clone())
            .await
            .expect("the relay binds")
            .with_signals(false);
        let relay_id = relay.endpoint_id();
        let cluster = relay.cluster().clone();
        let trigger = relay.shutdown_trigger();
        let router = relay
            .mount(iroh::protocol::Router::builder(relay_endpoint))
            .spawn();
        let running = tokio::spawn(relay.run());
        Self {
            relay_id,
            cluster,
            trigger,
            running,
            router,
            keys_file,
        }
    }

    /// Waits until the relay routes `path`, which an admitted session published.
    async fn routed(&self, path: &str) {
        step("the relay admits the session", async {
            self.cluster
                .origin
                .consume()
                .follow(path, None)
                .expect("a valid path")
                .available()
                .await
        })
        .await
        .expect("no error")
        .expect("the broadcast");
    }

    /// Waits for the relay to stop, and returns how long that took from `since`.
    async fn stopped(self, since: Instant) -> Duration {
        step("the relay to stop", self.running)
            .await
            .expect("the relay task")
            .expect("the relay drains cleanly");
        let took = since.elapsed();
        self.router.shutdown().await.ok();
        took
    }
}

/// A raw MoQ session over iroh that publishes at `path`, and ignores a GOAWAY.
struct RawClient {
    session: moq_net::Session,
    /// The published broadcast, and the task that drives the session.
    _held: Box<dyn std::any::Any + Send>,
}

impl RawClient {
    /// Dials `relay` from `client`, presenting `token` if set.
    async fn connect(
        client: &iroh::Endpoint,
        relay: iroh::EndpointId,
        path: &str,
        token: Option<String>,
    ) -> Self {
        let published = moq_tokio::origin::spawn();
        let broadcast = published
            .route(path, moq_net::origin::RouteOptions::default())
            .expect("a broadcast");
        let transport = step(
            "the iroh dial",
            moq_transport_iroh::Transport::connect(client, relay),
        )
        .await
        .expect("dials the relay");
        let mut moq = moq_net::Client::new().with_publisher(published.consume());
        if let Some(token) = token {
            // As an iroh-live node presents it: in the URL for the versions
            // whose SETUP carries no token, and in the SETUP.
            let url = format!("iroh://{relay}/?jwt={token}")
                .parse()
                .expect("a valid URL");
            moq = moq.with_url(url).with_token(moq_net::setup::Token {
                kind: moq_net::setup::Token::OUT_OF_BAND,
                value: token.into_bytes(),
            });
        }
        let (session, driver) = step(
            "the handshake",
            moq.connect(moq_net::time::Instant::now(), transport),
        )
        .await
        .expect("the relay admits the session");
        let driving =
            n0_future::task::AbortOnDropHandle::new(tokio::spawn(moq_net::time::run(driver)));
        Self {
            session,
            _held: Box::new((published, broadcast, driving)),
        }
    }

    /// Waits for the relay's GOAWAY.
    async fn goaway(&self) {
        let goaway = self.session.draining();
        step("the GOAWAY", kio::wait(|waiter| goaway.poll(waiter)))
            .await
            .expect("a GOAWAY before the session closed");
    }
}

fn signing_keys() -> KeySet {
    let key = Key::generate(Algorithm::HS256, None).expect("a key");
    KeySet {
        keys: vec![Arc::new(key)],
    }
}

/// Returns a JWT of `keys` that publishes under `studio/`, reads everything, and expires in `ttl`.
///
/// A grant to publish everywhere is cut to the client's own paths, so the
/// token names the root the tests publish under.
fn token(keys: &KeySet, ttl: Duration) -> String {
    let mut claims = Claims::default()
        .with_publish(["studio".parse::<moq_net::Prefix>().expect("a prefix")])
        .with_subscribe(["".parse::<moq_net::Prefix>().expect("a prefix")]);
    claims.expires = Some((SystemTime::now() + ttl).try_into().expect("after 1970"));
    keys.sign(&claims).expect("signed")
}

/// Reports whether `err` closed a session because its token expired.
fn expired(err: &moq_net::Error) -> bool {
    matches!(
        err,
        moq_net::Error::Expired | moq_net::Error::Session(moq_net::SessionError::Expired)
    )
}

/// Reports whether `err` closed a session because the relay refused its token.
fn unauthorized(err: &moq_net::Error) -> bool {
    matches!(
        err,
        moq_net::Error::Unauthorized | moq_net::Error::Session(moq_net::SessionError::Unauthorized)
    )
}

/// Reports whether `err` closed a session because it outlasted the drain's deadline.
fn cut_by_drain(err: &moq_net::Error) -> bool {
    matches!(
        err,
        moq_net::Error::GoawayTimeout
            | moq_net::Error::Session(moq_net::SessionError::GoawayTimeout)
    )
}

/// moq-relay's drain deadline, which the media relay keeps at its default.
const DRAIN_TIMEOUT: Duration = moq_relay::DEFAULT_DRAIN_TIMEOUT;

/// Asserts that `took`, from the start of a drain, ends at about its deadline.
fn ended_at_the_deadline(took: Duration) {
    assert!(
        took >= DRAIN_TIMEOUT - Duration::from_millis(500),
        "ended before the deadline, after {took:?}"
    );
    assert!(
        took < DRAIN_TIMEOUT + Duration::from_secs(4),
        "ended long after the deadline, after {took:?}"
    );
}

/// A drain sends a live iroh session a GOAWAY, and the relay returns once the client left.
#[tokio::test]
async fn an_iroh_session_gets_a_goaway_when_the_relay_drains() {
    let relay = Running::open().await;
    let client = endpoint().await;
    // A broadcast at the client's own path, which the relay sees once it admitted the session.
    let path = format!("live/{}/drain", client.id());
    let raw = RawClient::connect(&client, relay.relay_id, &path, None).await;
    relay.routed(&path).await;

    let since = Instant::now();
    relay.trigger.start();
    raw.goaway().await;
    // The drain waits for the iroh session, and ends as soon as the client leaves.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !relay.running.is_finished(),
        "the relay stopped before the iroh client left"
    );
    raw.session.abort(moq_net::Error::Cancel);
    let took = relay.stopped(since).await;
    assert!(took < Duration::from_secs(5), "the drain took {took:?}");
}

/// A token that expires during the drain closes its session then, not at the drain's deadline.
#[tokio::test]
async fn a_draining_iroh_session_closes_when_its_token_expires() {
    let keys = signing_keys();
    let relay = Running::private(&keys, Duration::from_secs(3600)).await;
    let client = endpoint().await;
    let token = token(&keys, Duration::from_secs(3));
    let raw = RawClient::connect(&client, relay.relay_id, "studio/expiring", Some(token)).await;
    relay.routed("studio/expiring").await;

    let since = Instant::now();
    relay.trigger.start();
    raw.goaway().await;
    // The client ignores the GOAWAY, so only the token's expiry ends the session early.
    let err = step("the session to close", raw.session.closed()).await;
    assert!(expired(&err), "closed with {err:?}");
    let took = relay.stopped(since).await;
    assert!(took < Duration::from_secs(6), "the drain took {took:?}");
}

/// A key removed during the drain closes the sessions of its tokens at once.
#[tokio::test]
async fn a_draining_iroh_session_closes_when_its_key_is_removed() {
    let keys = signing_keys();
    let relay = Running::private(&keys, Duration::from_secs(3600)).await;
    let client = endpoint().await;
    let token = token(&keys, Duration::from_secs(3600));
    let raw = RawClient::connect(&client, relay.relay_id, "studio/revoked", Some(token)).await;
    relay.routed("studio/revoked").await;

    let since = Instant::now();
    relay.trigger.start();
    raw.goaway().await;
    signing_keys()
        .to_file(relay.keys_file.as_ref().expect("a key file").path())
        .expect("writes the keys");
    let err = step("the session to close", raw.session.closed()).await;
    assert!(unauthorized(&err), "closed with {err:?}");
    let took = relay.stopped(since).await;
    assert!(took < Duration::from_secs(6), "the drain took {took:?}");
}

/// A session asked to reconnect at `--max-session` still closes when its token expires.
#[tokio::test]
async fn a_session_past_max_session_closes_when_its_token_expires() {
    let keys = signing_keys();
    let relay = Running::private(&keys, Duration::from_secs(1)).await;
    let client = endpoint().await;
    let token = token(&keys, Duration::from_secs(3));
    let since = Instant::now();
    let raw = RawClient::connect(&client, relay.relay_id, "studio/bounded", Some(token)).await;

    // The relay asks the client to reconnect at the bound, and the client ignores it.
    raw.goaway().await;
    let err = step("the session to close", raw.session.closed()).await;
    assert!(expired(&err), "closed with {err:?}");
    // Before the five seconds a reconnecting session gets.
    assert!(
        since.elapsed() < Duration::from_secs(5),
        "closed after {:?}",
        since.elapsed()
    );
    relay.trigger.start();
    relay.stopped(since).await;
}

/// A drain ends once an iroh-live node moved off, though the node dials the relay again on its GOAWAY.
///
/// The node keeps its old session until a new one is up, so the relay
/// serves the new one without counting it in the drain. Takes 15 seconds.
#[tokio::test]
async fn a_drain_ends_once_a_redialing_iroh_live_node_moved_off() {
    let relay = Running::open().await;
    let endpoint = endpoint().await;
    let node = iroh_live::Node::new(endpoint.clone(), LiveLayout::default().config());
    let link = node
        .attach_relay(RelayConfig::iroh(relay.relay_id))
        .expect("attach");
    let mut status = link.status();
    step("the relay link to connect", async {
        while status.get() != RelayStatus::Connected {
            status.updated().await.expect("link gone");
        }
    })
    .await;
    // A node redials on a GOAWAY only once its session lasted ten seconds,
    // so a relay that drains every session is not dialed in a loop.
    tokio::time::sleep(Duration::from_secs(11)).await;

    let since = Instant::now();
    relay.trigger.start();
    let took = relay.stopped(since).await;
    assert!(took < Duration::from_secs(5), "the drain took {took:?}");
    node.shutdown().await;
    endpoint.close().await;
}

/// An iroh client that ignores the GOAWAY is closed at the drain's deadline, and the relay then returns.
///
/// Takes the drain's ten seconds.
#[tokio::test]
async fn a_drain_closes_an_iroh_session_that_ignores_its_goaway() {
    let relay = Running::open().await;
    let client = endpoint().await;
    let path = format!("live/{}/stubborn", client.id());
    let raw = RawClient::connect(&client, relay.relay_id, &path, None).await;
    relay.routed(&path).await;

    let since = Instant::now();
    relay.trigger.start();
    raw.goaway().await;
    let err = step("the session to close", raw.session.closed()).await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    ended_at_the_deadline(since.elapsed());
    let took = relay.stopped(since).await;
    ended_at_the_deadline(took);
}

/// An iroh session that arrives during the drain gets no GOAWAY, and is closed at the drain's deadline.
///
/// A client that ignores its GOAWAY holds the drain open until the
/// deadline. Takes the drain's ten seconds.
#[tokio::test]
async fn an_iroh_session_that_arrives_during_the_drain_is_cut_at_its_deadline() {
    let relay = Running::open().await;
    let client = endpoint().await;
    let path = format!("live/{}/stubborn", client.id());
    let stubborn = RawClient::connect(&client, relay.relay_id, &path, None).await;
    relay.routed(&path).await;

    let since = Instant::now();
    relay.trigger.start();
    stubborn.goaway().await;

    let late_client = endpoint().await;
    let late_path = format!("live/{}/late", late_client.id());
    let late = RawClient::connect(&late_client, relay.relay_id, &late_path, None).await;
    relay.routed(&late_path).await;
    // The drain does not ask the late session to move.
    let goaway = late.session.draining();
    let asked = tokio::time::timeout(
        Duration::from_secs(2),
        kio::wait(|waiter| goaway.poll(waiter)),
    )
    .await;
    assert!(asked.is_err(), "the late session got a GOAWAY");

    let err = step("the late session to close", late.session.closed()).await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    ended_at_the_deadline(since.elapsed());
    let err = step("the stubborn session to close", stubborn.session.closed()).await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    let took = relay.stopped(since).await;
    ended_at_the_deadline(took);
}
