//! A key change ends the live browser sessions whose tokens its keys no longer verify, and only those.

mod common;

use std::{future::IntoFuture, time::Duration};

use iroh_live_node::test_util::step;
use moq_net::origin;

use self::common::*;

/// How long the relay takes at most to see a changed key file, with a margin.
const FILE_CHECK: Duration = Duration::from_millis(2500);

/// Connects a browser session to `relay` that presents `token` in its URL, if set.
///
/// It publishes what `publish` routes, and reads into `read`.
async fn browser(
    relay: &TestRelay,
    token: Option<&str>,
    publish: Option<&origin::Producer>,
    read: Option<&origin::Producer>,
) -> moq_tokio::Connection {
    let mut url = relay.url();
    if let Some(token) = token {
        url.query_pairs_mut().append_pair("jwt", token);
    }
    let mut client = noq_client();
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

/// Returns whether `path` is routed in `origin` within a short wait.
async fn reads_soon(origin: &origin::Consumer, path: &str) -> bool {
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

/// A browser reading with a token of a rotated key is cut off, and one reading a public prefix is not.
#[tokio::test]
async fn a_rotated_key_cuts_off_a_reader_and_leaves_a_public_one() {
    let keys = signing_keys();
    let mut config = iroh_live_relay::Config::default();
    config.auth.public_subscribe = vec![prefix("public")];
    let relay = TestRelay::with_config(config).keys(&keys).start().await;
    let published = moq_tokio::origin::spawn();
    let _route = published
        .route("public/cam", origin::RouteOptions::default())
        .expect("a broadcast");
    let _publisher = browser(
        &relay,
        Some(&jwt(&keys, claims(&["public"], &[""]))),
        Some(&published),
        None,
    )
    .await;

    let with_token = moq_tokio::origin::spawn();
    let reader = browser(
        &relay,
        Some(&jwt(&keys, claims(&["studio"], &[""]))),
        None,
        Some(&with_token),
    )
    .await;
    let without = moq_tokio::origin::spawn();
    let public = browser(&relay, None, None, Some(&without)).await;
    step("both readers see the broadcast", async {
        while !(reads_soon(&with_token.consume(), "public/cam").await
            && reads_soon(&without.consume(), "public/cam").await)
        {}
    })
    .await;

    relay.rotate_keys(&signing_keys());
    let _closed = step("the reader with a token to close", reader.closed()).await;
    assert!(survives(&public).await, "the public reader was closed");
}

/// A key file that is gone, or rotated away from a key, closes the browser sessions of its tokens.
#[tokio::test]
async fn a_key_change_closes_a_live_browser_session() {
    let keys = signing_keys();
    for remove in [false, true] {
        let relay = TestRelay::shipped().keys(&keys).start().await;
        let published = moq_tokio::origin::spawn();
        let _route = published
            .route("studio/cam", origin::RouteOptions::default())
            .expect("a broadcast");
        let session = browser(
            &relay,
            Some(&jwt(&keys, claims(&["studio"], &[""]))),
            Some(&published),
            None,
        )
        .await;
        routed(&relay.cluster.origin.consume(), "studio/cam").await;
        // The same key written as a single JWK changes the file and keeps the session.
        keys.keys[0]
            .to_file(relay.keys_file.as_ref().expect("a key file").path())
            .expect("writes the key");
        assert!(survives(&session).await, "the same key closed the session");
        if remove {
            std::fs::remove_file(relay.keys_file.as_ref().expect("a key file").path())
                .expect("removes the key file");
        } else {
            relay.rotate_keys(&signing_keys());
        }
        let _closed = step("the session to close", session.closed()).await;
        assert!(!routed_soon(&relay.cluster.origin, "studio/cam").await);
    }
}
