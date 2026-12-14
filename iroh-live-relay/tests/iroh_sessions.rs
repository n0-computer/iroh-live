//! iroh clients' sessions under moq-relay's lease and drain, against a client that ignores GOAWAY.
//!
//! These run on real iroh endpoints, so they keep tokio's real clock, and the
//! drain tests take moq-relay's ten-second drain timeout.

use std::{
    sync::{Arc, RwLock},
    time::{Duration, Instant, SystemTime},
};

use iroh_live_node::test_util::{endpoint, step};
use iroh_live_relay::{Access, Config, Relay, ShutdownTrigger};
use moq_auth::{Algorithm, Claims, Key, KeySet};
use moq_ext_access::{
    Grant,
    policy::{Decision, from_fn},
};
use moq_net::{Prefix, Prefixes, SessionError, origin};
use tokio::task::JoinHandle;

/// moq-relay's drain deadline, which the media relay keeps at its default.
const DRAIN_TIMEOUT: Duration = moq_relay::DEFAULT_DRAIN_TIMEOUT;

/// How long a test waits to show that something did not happen.
const ABSENT: Duration = Duration::from_secs(2);

/// A relay running in a task, drained with its trigger.
struct Running {
    relay_id: iroh::EndpointId,
    cluster: moq_relay::cluster::Cluster,
    access: Access,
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

    /// Starts a private relay whose iroh policy grants what `grant` holds at each decision.
    async fn deciding(grant: &Arc<RwLock<Grant>>) -> Self {
        let relay = Self::private(&signing_keys(), Duration::from_secs(3600)).await;
        let grant = grant.clone();
        relay
            .access
            .set_iroh_policy(from_fn(move |_request| -> Decision {
                Ok(grant.read().expect("poisoned").clone().into())
            }))
            .expect("a private relay");
        relay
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
        let access = relay.access().clone();
        let trigger = relay.shutdown_trigger();
        let router = relay
            .mount(iroh::protocol::Router::builder(relay_endpoint))
            .spawn();
        let running = tokio::spawn(relay.run());
        Self {
            relay_id,
            cluster,
            access,
            trigger,
            running,
            router,
            keys_file,
        }
    }

    /// Waits until the relay routes `path`, which an admitted session published.
    async fn routed(&self, path: &str) {
        assert!(
            available(&self.cluster.origin, path, step_timeout()).await,
            "the relay does not route {path}"
        );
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

/// A raw MoQ session over iroh that publishes and reads, and ignores a GOAWAY.
struct RawClient {
    session: moq_net::Session,
    /// Where the client publishes.
    published: origin::Producer,
    /// What the client reads from the relay.
    reads: origin::Producer,
    /// The client's broadcasts, and the task that drives the session.
    _held: Box<dyn std::any::Any + Send>,
}

impl RawClient {
    /// Dials `relay` from `client`, publishing at `path` and presenting `token` if set.
    async fn connect(
        client: &iroh::Endpoint,
        relay: iroh::EndpointId,
        path: &str,
        token: Option<String>,
    ) -> Self {
        Self::try_connect(client, relay, path, token)
            .await
            .expect("the relay admits the session")
    }

    async fn try_connect(
        client: &iroh::Endpoint,
        relay: iroh::EndpointId,
        path: &str,
        token: Option<String>,
    ) -> Result<Self, moq_net::Error> {
        let published = moq_tokio::origin::spawn();
        let reads = moq_tokio::origin::spawn();
        let broadcast = published
            .route(path, origin::RouteOptions::default())
            .expect("a broadcast");
        let transport = step(
            "the iroh dial",
            moq_transport_iroh::Transport::connect(client, relay),
        )
        .await
        .expect("dials the relay");
        let mut moq = moq_net::Client::new()
            .with_publisher(published.consume())
            .with_subscriber(reads.clone());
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
            moq.connect(moq_net::clock::Instant::now(), transport),
        )
        .await?;
        let driving =
            n0_future::task::AbortOnDropHandle::new(tokio::spawn(moq_net::clock::run(driver)));
        Ok(Self {
            session,
            published,
            reads,
            _held: Box::new((broadcast, driving)),
        })
    }

    /// Waits for the relay's GOAWAY.
    async fn goaway(&self) {
        let goaway = self.session.draining();
        step("the GOAWAY", kio::wait(|waiter| goaway.poll(waiter)))
            .await
            .expect("a GOAWAY before the session closed");
    }

    /// Reports whether the relay sent a GOAWAY within `within`.
    async fn got_goaway(&self, within: Duration) -> bool {
        let goaway = self.session.draining();
        tokio::time::timeout(within, kio::wait(|waiter| goaway.poll(waiter)))
            .await
            .is_ok()
    }
}

/// Reports whether `origin` routes `path` within `within`.
async fn available(origin: &origin::Producer, path: &str, within: Duration) -> bool {
    let consumer = origin.consume();
    let mut follow = consumer.follow(path, None).expect("a valid path");
    matches!(
        tokio::time::timeout(within, follow.available()).await,
        Ok(Ok(Some(_)))
    )
}

fn step_timeout() -> Duration {
    iroh_live_node::test_util::TIMEOUT
}

fn signing_keys() -> KeySet {
    let key = Key::generate(Algorithm::HS256, None).expect("a key");
    KeySet::new([Arc::new(key)]).expect("distinct key ids")
}

/// Returns a JWT of `keys` that publishes under `studio/`, reads everything, and expires in `ttl`.
///
/// A grant to publish everywhere is cut to the client's own paths, so the
/// token names the root the tests publish under.
fn token(keys: &KeySet, ttl: Duration) -> String {
    let mut claims = Claims::default()
        .with_publish(["studio".parse::<Prefix>().expect("a prefix")])
        .with_subscribe(["".parse::<Prefix>().expect("a prefix")]);
    claims.expires = Some((SystemTime::now() + ttl).try_into().expect("after 1970"));
    keys.sign(&claims).expect("signed")
}

fn prefixes(list: &[&str]) -> Prefixes {
    list.iter()
        .map(|prefix| prefix.parse::<Prefix>().expect("a prefix"))
        .collect()
}

fn unauthorized(err: &moq_net::Error) -> bool {
    matches!(err, moq_net::Error::Session(SessionError::Unauthorized))
}

fn cut_by_drain(err: &moq_net::Error) -> bool {
    matches!(err, moq_net::Error::Session(SessionError::GoawayTimeout))
}

/// Asserts that `took`, from a GOAWAY, ends at about the drain's deadline.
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
    let path = format!("live/{}/drain", client.id());
    let raw = RawClient::connect(&client, relay.relay_id, &path, None).await;
    relay.routed(&path).await;

    let since = Instant::now();
    relay.trigger.start();
    raw.goaway().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !relay.running.is_finished(),
        "the relay stopped before the iroh client left"
    );
    raw.session.abort(SessionError::Cancel.into());
    let took = relay.stopped(since).await;
    assert!(took < Duration::from_secs(5), "the drain took {took:?}");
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

/// An iroh client that ignores the GOAWAY is closed at the drain's deadline, and the relay then returns.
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

/// An iroh session that arrives during the drain gets a GOAWAY too, and is closed at the drain's deadline.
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
    late.goaway().await;

    let err = step("the late session to close", late.session.closed()).await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    ended_at_the_deadline(since.elapsed());
    let err = step("the stubborn session to close", stubborn.session.closed()).await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    let took = relay.stopped(since).await;
    ended_at_the_deadline(took);
}

/// A session whose token expires, and which ignores the GOAWAY, is closed at the drain's deadline.
#[tokio::test]
async fn an_expired_session_that_ignores_its_goaway_ends_at_the_drain_deadline() {
    let keys = signing_keys();
    let relay = Running::private(&keys, Duration::from_secs(3600)).await;
    let client = endpoint().await;
    let token = token(&keys, Duration::from_secs(2));
    let raw = RawClient::connect(&client, relay.relay_id, "studio/expiring", Some(token)).await;

    raw.goaway().await;
    let since = Instant::now();
    let err = step("the session to close", raw.session.closed()).await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    ended_at_the_deadline(since.elapsed());
}

/// A session past `--max-session`, which ignores the GOAWAY, is closed at the drain's deadline.
#[tokio::test]
async fn a_session_past_max_session_that_ignores_its_goaway_ends_at_the_drain_deadline() {
    let keys = signing_keys();
    let relay = Running::private(&keys, Duration::from_secs(1)).await;
    let client = endpoint().await;
    let token = token(&keys, Duration::from_secs(3600));
    let raw = RawClient::connect(&client, relay.relay_id, "studio/bounded", Some(token)).await;

    raw.goaway().await;
    let since = Instant::now();
    let err = step("the session to close", raw.session.closed()).await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    ended_at_the_deadline(since.elapsed());
}

/// A narrowed grant refuses new announces and subscribes at once, without a GOAWAY.
#[tokio::test]
async fn a_narrowed_grant_applies_to_new_announces_and_subscribes_at_once() {
    let grant = Arc::new(RwLock::new(Grant {
        publish: prefixes(&["studio"]),
        subscribe: prefixes(&[""]),
    }));
    let relay = Running::deciding(&grant).await;
    let client = endpoint().await;
    let raw = RawClient::connect(&client, relay.relay_id, "studio/first", None).await;
    relay.routed("studio/first").await;

    *grant.write().expect("poisoned") = Grant {
        publish: prefixes(&["studio/keep"]),
        subscribe: prefixes(&["studio"]),
    };
    relay.access.reauthorize_all();
    tokio::time::sleep(Duration::from_secs(1)).await;

    let kept = raw
        .published
        .route("studio/keep/cam", origin::RouteOptions::default())
        .expect("a broadcast");
    let cut = raw
        .published
        .route("studio/cut", origin::RouteOptions::default())
        .expect("a broadcast");
    relay.routed("studio/keep/cam").await;
    assert!(
        !available(&relay.cluster.origin, "studio/cut", ABSENT).await,
        "the relay took an announce the narrowed grant removed"
    );

    let readable = relay
        .cluster
        .origin
        .route("studio/late", origin::RouteOptions::default())
        .expect("a broadcast");
    let hidden = relay
        .cluster
        .origin
        .route("other/late", origin::RouteOptions::default())
        .expect("a broadcast");
    assert!(
        available(&raw.reads, "studio/late", step_timeout()).await,
        "the client cannot read what the narrowed grant keeps"
    );
    assert!(
        !available(&raw.reads, "other/late", ABSENT).await,
        "the client reads what the narrowed grant removed"
    );

    assert!(
        !raw.got_goaway(Duration::from_millis(100)).await,
        "a narrowed grant asked the client to reconnect"
    );
    drop((kept, cut, readable, hidden));
}

/// An iroh client whose policy grants nothing is refused as unauthorized.
#[tokio::test]
async fn an_iroh_client_granted_nothing_is_refused() {
    let grant = Arc::new(RwLock::new(Grant::nothing()));
    let relay = Running::deciding(&grant).await;
    let client = endpoint().await;
    // A client may finish its handshake before the relay's refusal arrives.
    let err = match RawClient::try_connect(&client, relay.relay_id, "studio/none", None).await {
        Ok(raw) => step("the refusal", raw.session.closed()).await,
        Err(err) => err,
    };
    assert!(unauthorized(&err), "refused with {err:?}");
}
