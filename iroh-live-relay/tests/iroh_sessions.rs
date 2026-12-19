//! iroh clients' sessions under moq-relay's lease and drain, on real endpoints and tokio's clock.

use std::{
    sync::{Arc, RwLock},
    time::{Duration, Instant, SystemTime},
};

use common::{TestRelay, claims, expiring_at, jwt, prefix, routed, routed_soon, signing_keys};
use iroh_live_node::test_util::{endpoint, step};
use moq_ext_access::{
    Grant,
    policy::{Decision, from_fn},
};
use moq_net::{SessionError, origin};

mod common;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// A raw MoQ session over iroh that publishes and reads, and ignores a GOAWAY.
struct RawClient {
    session: moq_net::Session,
    /// Where the client publishes.
    published: origin::Producer,
    /// What the client reads from the relay.
    reads: origin::Producer,
    /// The client's broadcasts, endpoint, and the task that drives the session.
    _held: Box<dyn std::any::Any + Send>,
}

impl RawClient {
    /// Dials `relay` from `client`, publishing at `path` and presenting `token` if set.
    async fn connect(
        client: &iroh::Endpoint,
        relay: &TestRelay,
        path: &str,
        token: Option<String>,
    ) -> Self {
        Self::try_connect(client, relay, path, token)
            .await
            .expect("the relay admits the session")
    }

    async fn try_connect(
        client: &iroh::Endpoint,
        relay: &TestRelay,
        path: &str,
        token: Option<String>,
    ) -> Result<Self, moq_net::Error> {
        let relay = relay.iroh_id;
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
            _held: Box::new((broadcast, driving, client.clone())),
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

    /// Waits for the session to close, and returns why.
    async fn closed(&self) -> moq_net::Error {
        step("the session to close", self.session.closed()).await
    }
}

/// Returns a private relay with a short drain, verifying JWTs of `keys`.
fn private(keys: &moq_auth::KeySet) -> common::TestRelayBuilder {
    TestRelay::shipped().keys(keys).drain_timeout(DRAIN_TIMEOUT)
}

/// Starts a private relay whose iroh policy grants what `grant` holds at each decision.
async fn deciding(grant: &Arc<RwLock<Grant>>) -> TestRelay {
    let relay = private(&signing_keys()).start().await;
    let grant = grant.clone();
    relay
        .access()
        .set_iroh_policy(from_fn(move |_request| -> Decision {
            Ok(grant.read().expect("poisoned").clone())
        }))
        .expect("a private relay");
    relay
}

/// Returns a JWT of `keys` that publishes under `studio/`, reads everything, and expires in `ttl`.
fn token(keys: &moq_auth::KeySet, ttl: Duration) -> String {
    jwt(
        keys,
        expiring_at(claims(&["studio"], &[""]), SystemTime::now() + ttl),
    )
}

/// Waits until `origin` stops routing `path`, which it routes now.
async fn withdrawn(origin: &origin::Producer, path: &str) {
    let consumer = origin.consume();
    let mut follow = consumer.follow(path, None).expect("a valid path");
    let first = step("the route", follow.available()).await;
    assert!(matches!(first, Ok(Some(_))), "{path} is not routed");
    let next = step("the withdrawal", follow.available()).await;
    assert!(matches!(next, Ok(None)), "{path} was not withdrawn");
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
        took >= DRAIN_TIMEOUT / 2,
        "ended before the deadline, after {took:?}"
    );
    assert!(
        took < DRAIN_TIMEOUT + Duration::from_secs(3),
        "ended long after the deadline, after {took:?}"
    );
}

#[tokio::test]
async fn an_iroh_session_gets_a_goaway_when_the_relay_drains() {
    let mut relay = TestRelay::shipped()
        .drain_timeout(Duration::from_secs(60))
        .start()
        .await;
    let client = endpoint().await;
    let path = format!("live/{}/drain", client.id());
    let raw = RawClient::connect(&client, &relay, &path, None).await;
    routed(&relay.cluster.origin.consume(), &path).await;

    let since = Instant::now();
    relay.drain();
    raw.goaway().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut relay.relay_task)
            .await
            .is_err(),
        "the relay stopped before the iroh client left"
    );
    raw.session.abort(SessionError::Cancel.into());
    let took = relay.stopped(since).await;
    assert!(took < Duration::from_secs(5), "the drain took {took:?}");
}

#[tokio::test]
async fn a_draining_iroh_session_closes_when_its_key_is_removed() {
    let keys = signing_keys();
    let relay = TestRelay::shipped()
        .keys(&keys)
        .drain_timeout(Duration::from_secs(60))
        .start()
        .await;
    let token = token(&keys, Duration::from_secs(3600));
    let raw = RawClient::connect(&endpoint().await, &relay, "studio/revoked", Some(token)).await;
    routed(&relay.cluster.origin.consume(), "studio/revoked").await;

    let since = Instant::now();
    relay.drain();
    raw.goaway().await;
    relay.rotate_keys(&signing_keys());
    let err = raw.closed().await;
    assert!(unauthorized(&err), "closed with {err:?}");
    let took = relay.stopped(since).await;
    assert!(took < Duration::from_secs(6), "the drain took {took:?}");
}

#[tokio::test]
async fn an_iroh_session_that_arrives_during_the_drain_is_cut_at_its_deadline() {
    let relay = TestRelay::shipped()
        .drain_timeout(DRAIN_TIMEOUT)
        .start()
        .await;
    let client = endpoint().await;
    let path = format!("live/{}/stubborn", client.id());
    let stubborn = RawClient::connect(&client, &relay, &path, None).await;
    routed(&relay.cluster.origin.consume(), &path).await;

    let since = Instant::now();
    relay.drain();
    stubborn.goaway().await;
    let late_client = endpoint().await;
    let late_path = format!("live/{}/late", late_client.id());
    let late = RawClient::connect(&late_client, &relay, &late_path, None).await;
    late.goaway().await;

    let err = late.closed().await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    ended_at_the_deadline(since.elapsed());
    let err = stubborn.closed().await;
    assert!(cut_by_drain(&err), "closed with {err:?}");
    let took = relay.stopped(since).await;
    ended_at_the_deadline(took);
}

#[tokio::test]
async fn a_session_that_ignores_its_goaway_at_its_end_is_cut_at_the_drain_deadline() {
    async fn cut(relay: &TestRelay, token: String) {
        let raw = RawClient::connect(&endpoint().await, relay, "studio/ending", Some(token)).await;
        raw.goaway().await;
        let since = Instant::now();
        let err = raw.closed().await;
        assert!(cut_by_drain(&err), "closed with {err:?}");
        ended_at_the_deadline(since.elapsed());
    }

    let keys = signing_keys();
    let expiring = private(&keys).start().await;
    let bounded = private(&keys)
        .max_session(Duration::from_secs(1))
        .start()
        .await;
    tokio::join!(
        cut(&expiring, token(&keys, Duration::from_secs(2))),
        cut(&bounded, token(&keys, Duration::from_secs(3600))),
    );
}

#[tokio::test]
async fn a_narrowed_grant_applies_to_announces_and_subscribes_at_once() {
    let grant = Arc::new(RwLock::new(Grant {
        publish: [prefix("studio")].into_iter().collect(),
        subscribe: [prefix("")].into_iter().collect(),
        expires: None,
    }));
    let relay = deciding(&grant).await;
    let raw = RawClient::connect(&endpoint().await, &relay, "studio/keep/cam", None).await;
    let cut = raw
        .published
        .route("studio/cut", origin::RouteOptions::default())
        .expect("a broadcast");
    let origin = &relay.cluster.origin;
    routed(&origin.consume(), "studio/keep/cam").await;
    routed(&origin.consume(), "studio/cut").await;

    *grant.write().expect("poisoned") = Grant {
        publish: [prefix("studio/keep")].into_iter().collect(),
        subscribe: [prefix("studio")].into_iter().collect(),
        expires: None,
    };
    relay.access().reauthorize_all();
    // On moq-lite-07 the client learns its narrowed grant and closes its own
    // session when it announces outside it, so it announces nothing new here.
    withdrawn(origin, "studio/cut").await;
    assert!(
        routed_soon(origin, "studio/keep/cam").await,
        "the narrowed grant withdrew what it keeps"
    );

    let readable = origin
        .route("studio/late", origin::RouteOptions::default())
        .expect("a broadcast");
    let hidden = origin
        .route("other/late", origin::RouteOptions::default())
        .expect("a broadcast");
    routed(&raw.reads.consume(), "studio/late").await;
    assert!(
        !routed_soon(&raw.reads, "other/late").await,
        "the client reads what the narrowed grant removed"
    );

    assert!(
        !raw.got_goaway(Duration::from_millis(100)).await,
        "a narrowed grant asked the client to reconnect"
    );
    drop((cut, readable, hidden));
}

#[tokio::test]
async fn an_iroh_client_granted_nothing_is_refused() {
    let grant = Arc::new(RwLock::new(Grant::nothing()));
    let relay = deciding(&grant).await;
    // A client may finish its handshake before the relay's refusal arrives.
    let client = endpoint().await;
    let err = match RawClient::try_connect(&client, &relay, "studio/none", None).await {
        Ok(raw) => raw.closed().await,
        Err(err) => err,
    };
    assert!(unauthorized(&err), "refused with {err:?}");
}

#[tokio::test]
async fn the_relay_caps_iroh_sessions_and_frees_their_slots() {
    let mut relay = TestRelay::shipped();
    relay.iroh_live_config().max_iroh_sessions = 2;
    relay.iroh_live_config().max_iroh_sessions_per_peer = 1;
    let relay = relay.start().await;
    let (alice, bob, carol) = (endpoint().await, endpoint().await, endpoint().await);
    // Dials until the relay routes the client's broadcast, as a slot may free late.
    let admitted = async |client: &iroh::Endpoint| {
        let path = format!("live/{}/cam", client.id());
        step("the relay admits the client", async {
            loop {
                if let Ok(raw) = RawClient::try_connect(client, &relay, &path, None).await
                    && routed_soon(&relay.cluster.origin, &path).await
                {
                    return raw;
                }
            }
        })
        .await
    };
    let too_many = async |client: &iroh::Endpoint| {
        let path = format!("live/{}/more", client.id());
        let err = match RawClient::try_connect(client, &relay, &path, None).await {
            Ok(raw) => raw.closed().await,
            Err(err) => err,
        };
        matches!(err, moq_net::Error::Session(SessionError::TooManyRequests))
    };

    let first = admitted(&alice).await;
    assert!(too_many(&alice).await, "past the client's share");
    let _bob = admitted(&bob).await;
    assert!(too_many(&carol).await, "past the total");
    first.session.abort(SessionError::Cancel.into());
    let _carol = admitted(&carol).await;
}
