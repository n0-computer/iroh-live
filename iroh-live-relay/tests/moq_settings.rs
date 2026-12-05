//! The relay's own certificate, and moq-relay's settings through the `[moq]` table.

use std::{future::IntoFuture, path::PathBuf, time::Duration};

use iroh_live_node::test_util::{endpoint, step};
use iroh_live_relay::{Config, Relay};
use moq_net::origin;
use n0_future::task::AbortOnDropHandle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A relay and its router, which serve until dropped.
struct Running {
    relay_quic: std::net::SocketAddr,
    http: Option<std::net::SocketAddr>,
    https: Option<std::net::SocketAddr>,
    internal: Option<std::net::SocketAddr>,
    cluster: moq_relay::cluster::Cluster,
    _router: iroh::protocol::Router,
    _task: AbortOnDropHandle<()>,
}

/// Starts an open relay on a free local port with `config`.
async fn start(mut config: Config) -> Running {
    let _ = tracing_subscriber::fmt::try_init();
    config.bind = "127.0.0.1:0".parse().expect("an address");
    config.auth.open = true;
    let endpoint = endpoint().await;
    let relay = Relay::bind(config, endpoint.clone())
        .await
        .expect("the relay binds")
        .with_signals(false);
    Running {
        relay_quic: relay.quic_addr(),
        http: relay.http_addr(),
        https: relay.https_addr(),
        internal: relay.internal_addr(),
        cluster: relay.cluster().clone(),
        _router: relay
            .mount(iroh::protocol::Router::builder(endpoint))
            .spawn(),
        _task: AbortOnDropHandle::new(tokio::spawn(async move {
            relay.run().await.expect("the relay runs");
        })),
    }
}

/// Returns the path of a file in `tests/data`.
fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

/// Returns a config that serves the `localhost` test certificate.
fn with_certificate() -> Config {
    let mut config = Config::default();
    config.tls_cert = Some(data("localhost.crt"));
    config.tls_key = Some(data("localhost.key"));
    config
}

/// Returns a moq-tokio client that trusts only the `localhost` test certificate.
fn trusting_client() -> moq_tokio::Client {
    let mut connect = moq_tokio::connect::Config::default();
    connect.tls.root = vec![data("localhost.crt")];
    connect
        .init(moq_tokio::quic::Config::default())
        .expect("a client")
        .with_reconnect(false)
}

/// With a certificate, WebTransport and the viewer over HTTPS share its port, and both present it.
#[tokio::test]
async fn a_certificate_of_its_own_serves_webtransport_and_https() {
    let relay = start(with_certificate()).await;
    let https = relay.https.expect("an HTTPS listener");
    assert_eq!(https.port(), relay.relay_quic.port());

    let url: url::Url = format!("https://localhost:{}", relay.relay_quic.port())
        .parse()
        .expect("a url");
    let _session = step(
        "the WebTransport session",
        trusting_client().connect(url).into_future(),
    )
    .await
    .expect("the relay presents the certificate over QUIC");

    let pem = std::fs::read(data("localhost.crt")).expect("reads the certificate");
    let client = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(&pem).expect("a certificate")])
        .build()
        .expect("an HTTPS client");
    let page = step(
        "the viewer over HTTPS",
        client
            .get(format!("https://localhost:{}/", https.port()))
            .send(),
    )
    .await
    .expect("the relay presents the certificate over HTTPS");
    assert!(page.status().is_success());
    let body = page.text().await.expect("a body");
    assert!(
        body.contains("<html") || body.contains("<!DOCTYPE"),
        "{body}"
    );
}

/// With a certificate, `--http-bind` adds the viewer over plain HTTP next to the HTTPS one.
#[tokio::test]
async fn a_certificate_and_http_bind_serve_both_viewers() {
    let mut config = with_certificate();
    config.http_bind = Some("127.0.0.1:0".parse().expect("an address"));
    let relay = start(config).await;
    let http = relay.http.expect("a plain HTTP listener");
    let https = relay.https.expect("an HTTPS listener");
    assert_ne!(http.port(), https.port());
    let page = step(
        "the viewer over plain HTTP",
        reqwest::get(format!("http://127.0.0.1:{}/", http.port())),
    )
    .await
    .expect("the relay serves plain HTTP");
    assert!(page.status().is_success());
}

/// With a certificate, the HTTPS port also takes a MoQ session over TLS, which the relay admits like any other.
#[tokio::test]
async fn the_https_port_admits_a_tls_session() {
    let relay = start(with_certificate()).await;
    let https = relay.https.expect("an HTTPS listener");
    let published = moq_tokio::origin::spawn();
    let _broadcast = published
        .route("anon/over-tls", origin::RouteOptions::default())
        .expect("a broadcast");
    let url: url::Url = format!("tls://localhost:{}", https.port())
        .parse()
        .expect("a url");
    let _session = step(
        "the session over TLS",
        trusting_client()
            .with_publisher(published.consume())
            .connect(url)
            .into_future(),
    )
    .await
    .expect("the relay admits a session over TLS");
    let mut follow = relay
        .cluster
        .origin
        .consume()
        .follow("anon/over-tls", None)
        .expect("a valid path");
    let routed = tokio::time::timeout(Duration::from_secs(10), follow.available()).await;
    assert!(
        matches!(routed, Ok(Ok(Some(_)))),
        "the broadcast published over TLS never reached the relay"
    );
}

/// `[moq.internal] listen` opens moq-relay's ops listener, which serves `/metrics`.
#[tokio::test]
async fn the_moq_table_opens_the_metrics_listener() {
    let mut config = Config::default();
    config.moq = toml::from_str("[internal]\nlisten = \"127.0.0.1:0\"\n").expect("moq settings");
    let relay = start(config).await;
    let internal = relay.internal.expect("an internal listener");
    let mut stream = tokio::net::TcpStream::connect(internal)
        .await
        .expect("connects");
    let request = format!("GET /metrics HTTP/1.1\r\nHost: {internal}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("writes");
    let mut response = String::new();
    step("the metrics", stream.read_to_string(&mut response))
        .await
        .expect("reads");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("# EOF"), "{response}");
}

/// A relay that names another in `[moq.cluster] connect` reads the broadcasts published there.
#[tokio::test]
async fn a_relay_clusters_through_the_moq_table() {
    let upstream = start(with_certificate()).await;
    let mut config = Config::default();
    config.moq = toml::from_str(&format!(
        "[cluster]\nconnect = [\"https://localhost:{}\"]\n[connect.tls]\nroot = [{:?}]\n",
        upstream.relay_quic.port(),
        data("localhost.crt"),
    ))
    .expect("moq settings");
    let edge = start(config).await;

    let published = moq_tokio::origin::spawn();
    let _broadcast = published
        .route("anon/clustered", origin::RouteOptions::default())
        .expect("a broadcast");
    let url: url::Url = format!("https://localhost:{}", upstream.relay_quic.port())
        .parse()
        .expect("a url");
    let _publisher = step(
        "the publisher",
        trusting_client()
            .with_publisher(published.consume())
            .connect(url)
            .into_future(),
    )
    .await
    .expect("the upstream relay admits the publisher");

    let mut follow = edge
        .cluster
        .origin
        .consume()
        .follow("anon/clustered", None)
        .expect("a valid path");
    let routed = tokio::time::timeout(Duration::from_secs(10), follow.available()).await;
    assert!(
        matches!(routed, Ok(Ok(Some(_)))),
        "the edge relay never saw the upstream broadcast"
    );
}
