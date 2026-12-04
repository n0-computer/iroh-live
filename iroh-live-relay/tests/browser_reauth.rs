//! A key change ends the live browser sessions whose tokens its keys no longer verify, and only those.

use std::{
    future::IntoFuture,
    sync::Arc,
    time::{Duration, SystemTime},
};

use iroh_live_node::test_util::{endpoint, step};
use iroh_live_relay::{Config, Relay};
use moq_auth::{Algorithm, Claims, Key, KeySet};
use moq_net::origin;
use n0_future::task::AbortOnDropHandle;

/// How long the relay takes at most to see a changed key file, with a margin.
const FILE_CHECK: Duration = Duration::from_millis(2500);

/// A private relay that verifies JWTs with the keys in a file, and its router.
struct Running {
    port: u16,
    keys_file: tempfile::NamedTempFile,
    cluster: moq_relay::cluster::Cluster,
    _router: iroh::protocol::Router,
    _task: AbortOnDropHandle<()>,
}

/// Starts a relay with `keys` in its key file, whose sessions without a token read under `public`.
async fn start(keys: &KeySet, public: &[&str]) -> Running {
    let keys_file = tempfile::Builder::new()
        .suffix(".json")
        .tempfile()
        .expect("a temp file");
    keys.to_file(keys_file.path()).expect("writes the keys");
    let endpoint = endpoint().await;
    let mut config = Config::default();
    config.bind = "127.0.0.1:0".parse().expect("an address");
    config.auth.key = Some(keys_file.path().to_owned());
    config.auth.public.subscribe = public.iter().map(|path| prefix(path)).collect();
    let relay = Relay::bind(config, endpoint.clone())
        .await
        .expect("the relay binds")
        .with_signals(false);
    let port = relay.quic_addr().port();
    let cluster = relay.cluster().clone();
    let router = relay
        .mount(iroh::protocol::Router::builder(endpoint))
        .spawn();
    let task = AbortOnDropHandle::new(tokio::spawn(async move {
        relay.run().await.expect("the relay runs");
    }));
    Running {
        port,
        keys_file,
        cluster,
        _router: router,
        _task: task,
    }
}

impl Running {
    /// Connects a browser session that presents `token` in its URL, if set.
    ///
    /// It publishes what `publish` routes, and reads into `read`.
    async fn browser(
        &self,
        token: Option<&str>,
        publish: Option<&origin::Producer>,
        read: Option<&origin::Producer>,
    ) -> moq_tokio::Connection {
        let mut url: url::Url = format!("https://localhost:{}", self.port)
            .parse()
            .expect("a url");
        if let Some(token) = token {
            url.query_pairs_mut().append_pair("jwt", token);
        }
        let mut connect = moq_tokio::connect::Config::default();
        connect.tls.insecure = Some(true);
        let mut client = connect
            .init(moq_tokio::quic::Config::default())
            .expect("a client")
            .with_reconnect(false);
        if let Some(publish) = publish {
            client = client.with_publisher(publish.consume());
        }
        if let Some(read) = read {
            client = client.with_subscriber(read.clone());
        }
        step("the browser session", client.connect(url).into_future())
            .await
            .expect("the relay admits the session")
    }

    /// Returns whether `path` is routed in the relay within a short wait.
    async fn routed_soon(&self, path: &str) -> bool {
        routed_soon(&self.cluster.origin.consume(), path).await
    }
}

/// Returns whether `path` is routed in `origin` within a short wait.
async fn routed_soon(origin: &origin::Consumer, path: &str) -> bool {
    let mut follow = origin.follow(path, None).expect("a valid path");
    matches!(
        tokio::time::timeout(Duration::from_millis(500), follow.available()).await,
        Ok(Ok(Some(_)))
    )
}

/// Reports whether `session` is still open after the relay saw a key change.
async fn survives(session: &moq_tokio::Connection) -> bool {
    tokio::time::timeout(FILE_CHECK, session.closed())
        .await
        .is_err()
}

fn prefix(path: &str) -> moq_net::Prefix {
    path.parse().expect("a prefix")
}

fn signing_keys() -> KeySet {
    let key = Key::generate(Algorithm::HS256, None).expect("a key");
    KeySet {
        keys: vec![Arc::new(key)],
    }
}

/// Returns a JWT that publishes under `publish` and reads everything, for an hour.
fn token(keys: &KeySet, publish: &str) -> String {
    let mut claims = Claims::default()
        .with_publish([prefix(publish)])
        .with_subscribe([prefix("")]);
    claims.expires = Some(
        (SystemTime::now() + Duration::from_secs(3600))
            .try_into()
            .expect("after 1970"),
    );
    keys.sign(&claims).expect("signed")
}

/// Starts a relay with `keys` and a browser publishing `studio/cam` with a token of them.
///
/// Returns the relay, the browser's session, and what keeps the broadcast published.
async fn publishing(keys: &KeySet) -> (Running, moq_tokio::Connection, Box<dyn std::any::Any>) {
    let relay = start(keys, &[]).await;
    let published = moq_tokio::origin::spawn();
    let route = published
        .route("studio/cam", origin::RouteOptions::default())
        .expect("a broadcast");
    let session = relay
        .browser(Some(&token(keys, "studio")), Some(&published), None)
        .await;
    step("the broadcast", async {
        while !relay.routed_soon("studio/cam").await {}
    })
    .await;
    (relay, session, Box::new((published, route)))
}

/// A browser publishing with a token of a key the operator rotated out is closed, without dialing again.
///
/// Before that, the same key written as a single JWK instead of a set
/// changes the file, so the relay verifies the token again, and keeps the
/// session.
#[tokio::test]
async fn a_rotated_key_closes_a_live_browser_session() {
    let old = signing_keys();
    let (relay, session, _published) = publishing(&old).await;

    old.keys[0]
        .to_file(relay.keys_file.path())
        .expect("writes the key");
    assert!(survives(&session).await, "the same key closed the session");
    assert!(relay.routed_soon("studio/cam").await);

    signing_keys()
        .to_file(relay.keys_file.path())
        .expect("writes the keys");
    let _closed = step("the session to close", session.closed()).await;
    assert!(!relay.routed_soon("studio/cam").await);
}

/// A browser reading with a token of a rotated key is cut off, and one reading a public prefix is not.
#[tokio::test]
async fn a_rotated_key_cuts_off_a_reader_and_leaves_a_public_one() {
    let keys = signing_keys();
    let relay = start(&keys, &["public"]).await;
    let published = moq_tokio::origin::spawn();
    let _route = published
        .route("public/cam", origin::RouteOptions::default())
        .expect("a broadcast");
    let _publisher = relay
        .browser(Some(&token(&keys, "public")), Some(&published), None)
        .await;

    let with_token = moq_tokio::origin::spawn();
    let reader = relay
        .browser(Some(&token(&keys, "studio")), None, Some(&with_token))
        .await;
    let without = moq_tokio::origin::spawn();
    let public = relay.browser(None, None, Some(&without)).await;
    step("both readers see the broadcast", async {
        while !(routed_soon(&with_token.consume(), "public/cam").await
            && routed_soon(&without.consume(), "public/cam").await)
        {}
    })
    .await;

    signing_keys()
        .to_file(relay.keys_file.path())
        .expect("writes the keys");
    let _closed = step("the reader with a token to close", reader.closed()).await;
    assert!(survives(&public).await, "the public reader was closed");
}

/// A key file that is gone refuses every JWT, and closes the browser sessions it admitted.
#[tokio::test]
async fn a_removed_key_file_closes_a_live_browser_session() {
    let keys = signing_keys();
    let (relay, session, _published) = publishing(&keys).await;

    std::fs::remove_file(relay.keys_file.path()).expect("removes the key file");
    let _closed = step("the session to close", session.closed()).await;
    assert!(!relay.routed_soon("studio/cam").await);
}
