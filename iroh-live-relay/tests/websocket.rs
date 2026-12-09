//! The relay's HTTP port serves the web viewer and moq-relay's WebSocket fallback side by side.

use std::future::IntoFuture;

use iroh_live_node::test_util::{endpoint, step};
use iroh_live_relay::{Config, Relay, WebSocketFallback};
use moq_net::origin;
use n0_future::task::AbortOnDropHandle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A relay on a free port shared by QUIC and HTTP, with its router.
struct Running {
    port: u16,
    _router: iroh::protocol::Router,
    _task: AbortOnDropHandle<()>,
}

/// Starts an open relay on loopback.
async fn start() -> Running {
    let mut config = Config::default();
    config.bind = "127.0.0.1:0".parse().expect("an address");
    config.auth.open = true;
    start_with(config).await
}

/// Returns the config of a private relay on every address, whose public area `demo/` sessions without a token read.
fn private_beyond_loopback() -> Config {
    let mut config = Config::default();
    config.bind = "[::]:0".parse().expect("an address");
    config.auth.public_subscribe = vec!["demo".parse().expect("a prefix")];
    config
}

async fn start_with(config: Config) -> Running {
    let endpoint = endpoint().await;
    let relay = Relay::bind(config, endpoint.clone())
        .await
        .expect("the relay binds")
        .with_signals(false);
    let port = relay.http_addr().port();
    assert_eq!(port, relay.quic_addr().port());
    let router = relay
        .mount(iroh::protocol::Router::builder(endpoint))
        .spawn();
    let task = AbortOnDropHandle::new(tokio::spawn(async move {
        relay.run().await.expect("the relay runs");
    }));
    Running {
        port,
        _router: router,
        _task: task,
    }
}

/// Returns a moq-tokio client that trusts the relay's self-signed certificate.
fn client() -> moq_tokio::Client {
    let mut connect = moq_tokio::connect::Config::default();
    connect.tls.insecure = Some(true);
    connect
        .init(moq_tokio::quic::Config::default())
        .expect("a client")
        .with_reconnect(false)
}

/// Sends a plain HTTP/1.1 GET for `path` and returns the response head and body.
async fn get(port: u16, path: &str) -> String {
    request(port, "GET", path).await
}

/// Sends a plain HTTP/1.1 request with `method` for `path` and returns the response head and body.
async fn request(port: u16, method: &str, path: &str) -> String {
    request_with(port, method, path, "").await
}

/// Sends a plain HTTP/1.1 request with `method` for `path` and the `headers` lines, and returns the response head and body.
async fn request_with(port: u16, method: &str, path: &str, headers: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connects");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\r\n"
    );
    stream.write_all(request.as_bytes()).await.expect("writes");
    let mut response = String::new();
    stream.read_to_string(&mut response).await.expect("reads");
    response
}

/// A browser loads the viewer over plain HTTP from the root and by file name, with the WebSocket fallback served or not.
///
/// Without the fallback moq-relay has no route at `/` or below it, so the
/// viewer must not depend on its routes to be reached.
#[tokio::test]
async fn a_plain_get_serves_the_viewer() {
    let open = start().await;
    let private = start_with(private_beyond_loopback()).await;
    for relay in [&open, &private] {
        for path in ["/", "/?name=hello", "/index.html", "/publish.html"] {
            let response = step("the viewer", get(relay.port, path)).await;
            assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
            assert!(response.contains("text/html"), "{path}: {response}");
            assert!(response.contains("<script"), "{path}: {response}");
            // An old `?jwt=` link must not leave in a `Referer`.
            let head = response.to_ascii_lowercase();
            assert!(
                head.contains("referrer-policy: no-referrer"),
                "{path}: {response}"
            );
        }
        let response = step("the fingerprint", get(relay.port, "/certificate.sha256")).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }
}

/// A HEAD of the viewer answers as its GET does, without the body.
#[tokio::test]
async fn a_head_of_the_viewer_answers_like_its_get() {
    let relay = start().await;
    for path in ["/", "/index.html"] {
        let response = step("the viewer", request(relay.port, "HEAD", path)).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
        assert!(response.contains("text/html"), "{path}: {response}");
        assert!(!response.contains("<html"), "{path}: {response}");
    }
}

/// moq-relay's routes answer beside the viewer, and a path that is neither gets a 404, with the WebSocket fallback served or not.
#[tokio::test]
async fn the_relay_routes_answer_beside_the_viewer() {
    let open = start().await;
    let mut off = Config::default();
    off.bind = "127.0.0.1:0".parse().expect("an address");
    off.auth.open = true;
    off.websocket = WebSocketFallback::Off;
    let off = start_with(off).await;
    for relay in [&open, &off] {
        for path in ["/health", "/announced", "/announced/anon"] {
            let response = step("a relay route", get(relay.port, path)).await;
            assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
            assert!(!response.contains("<script"), "{path}: {response}");
        }
        // moq-relay's fetch route parses the group before it waits for the
        // broadcast, so a bad one answers at once, and not with a 404.
        let response = step(
            "a fetch",
            get(relay.port, "/fetch/anon/missing/track?group=invalid"),
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        for path in ["/nothing-here.js", "//index.html"] {
            let response = step("no such file", get(relay.port, path)).await;
            assert!(response.starts_with("HTTP/1.1 4"), "{path}: {response}");
            assert!(!response.contains("<script"), "{path}: {response}");
        }
        // A browser ignores an upgrade it did not ask for, and loads the page.
        let response = step(
            "the viewer",
            request_with(relay.port, "GET", "/", "Upgrade: h2c\r\n"),
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("<script"), "{response}");
    }
}

/// Dials the relay at `port` over the WebSocket fallback, as a client without WebTransport.
async fn websocket(port: u16) -> moq_tokio::Result<moq_tokio::Connection> {
    let url = format!("ws://127.0.0.1:{port}/demo");
    step(
        "the WebSocket session",
        client()
            .with_subscriber(moq_tokio::origin::spawn())
            .connect(url.parse::<url::Url>().expect("a url"))
            .into_future(),
    )
    .await
}

/// A private relay beyond loopback serves the WebSocket fallback for its public area, or when asked to.
///
/// Without a public area a session from another machine would have nothing
/// to read, since the relay refuses a token over `ws://` from there.
#[tokio::test]
async fn a_private_relay_beyond_loopback_serves_websocket_for_a_public_area_or_when_asked() {
    let mut config = private_beyond_loopback();
    config.auth.public_subscribe.clear();
    // A reader with a chain from this principal is the only one admitted.
    config.auth.rcan_principals = vec![iroh::SecretKey::generate().public()];
    // Whether the relay refused the session itself, rather than serving no
    // fallback to dial.
    let refused = |result: moq_tokio::Result<moq_tokio::Connection>| {
        result.is_err_and(|err| format!("{err:?}").contains("Unauthorized"))
    };
    let relay = start_with(config.clone()).await;
    let result = websocket(relay.port).await;
    assert!(result.is_err() && !refused(result), "no fallback to dial");

    let relay = start_with(private_beyond_loopback()).await;
    let session = websocket(relay.port)
        .await
        .expect("the public area's fallback");
    assert_eq!(session.transport(), Some(moq_tokio::Transport::WebSocket));

    config.websocket = WebSocketFallback::On;
    let relay = start_with(config).await;
    // Served, and the session refused: it reads nothing without a token.
    assert!(
        refused(websocket(relay.port).await),
        "the fallback is served"
    );

    let mut config = private_beyond_loopback();
    config.bind = "127.0.0.1:0".parse().expect("an address");
    let relay = start_with(config).await;
    let _session = websocket(relay.port)
        .await
        .expect("the fallback connects on loopback");
}

/// A client without WebTransport reads over the WebSocket fallback what another published over WebTransport.
#[tokio::test]
async fn a_websocket_session_reads_a_webtransport_broadcast() {
    let relay = start().await;
    let published = moq_tokio::origin::spawn();
    let broadcast = published
        .route("anon/over-ws", origin::RouteOptions::default())
        .expect("a broadcast");
    let track = broadcast
        .broadcast()
        .create_track(
            "data",
            moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
        )
        .expect("a track");
    let group = track
        .append_group(moq_net::frame::Frame::new(
            moq_net::Timestamp::ZERO,
            b"hello".as_slice(),
        ))
        .expect("a group");
    group.finish().expect("finishes");
    let url = format!("https://localhost:{}", relay.port);
    let _publisher = step(
        "the WebTransport session",
        client()
            .with_publisher(published.consume())
            .connect(url.parse::<url::Url>().expect("a url"))
            .into_future(),
    )
    .await
    .expect("the publisher connects");

    let read = moq_tokio::origin::spawn();
    let url = format!("ws://localhost:{}/", relay.port);
    let session = step(
        "the WebSocket session",
        client()
            .with_subscriber(read.clone())
            .connect(url.parse::<url::Url>().expect("a url"))
            .into_future(),
    )
    .await
    .expect("the WebSocket session connects");
    assert_eq!(session.transport(), Some(moq_tokio::Transport::WebSocket));
    let broadcast = step("the broadcast", async {
        read.consume()
            .follow("anon/over-ws", None)
            .expect("a valid path")
            .available()
            .await
    })
    .await
    .expect("no error")
    .expect("the broadcast");
    let track = broadcast.track("data").expect("a track");
    let frame = step("the frame", async {
        let mut subscriber = track.subscribe(None).await.expect("subscribes");
        let mut group = subscriber
            .recv_group()
            .await
            .expect("no error")
            .expect("a group");
        group
            .read_frame()
            .await
            .expect("no error")
            .expect("a frame")
    })
    .await;
    assert_eq!(&frame.payload[..], b"hello");
}
