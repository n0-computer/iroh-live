//! Live browser sessions are decided again when the relay's access changes, as iroh sessions are.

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

/// A private relay that verifies JWTs with the keys in a file, and its router.
struct Running {
    port: u16,
    keys_file: tempfile::NamedTempFile,
    cluster: moq_relay::cluster::Cluster,
    _router: iroh::protocol::Router,
    _task: AbortOnDropHandle<()>,
}

async fn start(keys: &KeySet) -> Running {
    let keys_file = tempfile::Builder::new()
        .suffix(".json")
        .tempfile()
        .expect("a temp file");
    keys.to_file(keys_file.path()).expect("writes the keys");
    let endpoint = endpoint().await;
    let mut config = Config::default();
    config.bind = "127.0.0.1:0".parse().expect("an address");
    config.auth.key = Some(keys_file.path().to_owned());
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

fn signing_keys() -> KeySet {
    let key = Key::generate(Algorithm::HS256, None).expect("a key");
    KeySet {
        keys: vec![Arc::new(key)],
    }
}

/// Returns a JWT that publishes under `studio` and reads everything, for an hour.
fn studio_token(keys: &KeySet) -> String {
    let prefix = |path: &str| path.parse::<moq_net::Prefix>().expect("a prefix");
    let mut claims = Claims::default()
        .with_publish([prefix("studio")])
        .with_subscribe([prefix("")]);
    claims.expires = Some(
        (SystemTime::now() + Duration::from_secs(3600))
            .try_into()
            .expect("after 1970"),
    );
    keys.sign(&claims).expect("signed")
}

/// Returns whether `path` is routed in `cluster` within a short wait.
async fn routed_soon(cluster: &moq_relay::cluster::Cluster, path: &str) -> bool {
    let mut follow = cluster
        .origin
        .consume()
        .follow(path, None)
        .expect("a valid path");
    matches!(
        tokio::time::timeout(Duration::from_millis(500), follow.available()).await,
        Ok(Ok(Some(_)))
    )
}

/// A browser publishing with a token of a key the operator rotated out is closed, without dialing again.
#[tokio::test]
async fn a_rotated_key_closes_a_live_browser_session() {
    let old = signing_keys();
    let relay = start(&old).await;

    let browser = moq_tokio::origin::spawn();
    let _route = browser
        .route("studio/cam", origin::RouteOptions::default())
        .expect("a broadcast");
    let mut url: url::Url = format!("https://localhost:{}", relay.port)
        .parse()
        .expect("a url");
    url.query_pairs_mut()
        .append_pair("jwt", &studio_token(&old));
    let mut connect = moq_tokio::connect::Config::default();
    connect.tls.insecure = Some(true);
    let client = connect
        .init(moq_tokio::quic::Config::default())
        .expect("a client")
        .with_reconnect(false);
    let session = step(
        "the browser session",
        client
            .with_publisher(browser.consume())
            .connect(url)
            .into_future(),
    )
    .await
    .expect("the relay admits the token");
    step("the broadcast", async {
        while !routed_soon(&relay.cluster, "studio/cam").await {}
    })
    .await;

    // The same key written again keeps the session.
    old.to_file(relay.keys_file.path())
        .expect("writes the keys");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(routed_soon(&relay.cluster, "studio/cam").await);

    signing_keys()
        .to_file(relay.keys_file.path())
        .expect("writes the keys");
    let _closed = step("the session to close", session.closed()).await;
    assert!(!routed_soon(&relay.cluster, "studio/cam").await);
}
