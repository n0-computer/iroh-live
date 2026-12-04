//! iroh clients' sessions drain with moq-relay's own, with a GOAWAY.

use iroh_live_node::test_util::{endpoint, step};
use iroh_live_relay::{Config, Relay};

/// A drain sends a live iroh session a GOAWAY, and the relay returns once the client left.
#[tokio::test]
async fn an_iroh_session_gets_a_goaway_when_the_relay_drains() {
    let relay_endpoint = endpoint().await;
    let mut config = Config::default();
    config.bind = "127.0.0.1:0".parse().expect("an address");
    config.auth.open = true;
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
    let mut running = tokio::spawn(relay.run());

    let client = endpoint().await;
    // A broadcast at the client's own path, which the relay sees once it admitted the session.
    let path = format!("live/{}/drain", client.id());
    let published = moq_tokio::origin::spawn();
    let _broadcast = published
        .route(path.as_str(), moq_net::origin::RouteOptions::default())
        .expect("a broadcast");
    let transport = step(
        "the iroh dial",
        moq_transport_iroh::Transport::connect(&client, relay_id),
    )
    .await
    .expect("dials the relay");
    let (session, driver) = step(
        "the handshake",
        moq_net::Client::new()
            .with_publisher(published.consume())
            .connect(moq_net::time::Instant::now(), transport),
    )
    .await
    .expect("the relay admits the session");
    let driving = tokio::spawn(moq_net::time::run(driver));
    step("the relay admits the session", async {
        cluster
            .origin
            .consume()
            .follow(path.as_str(), None)
            .expect("a valid path")
            .available()
            .await
    })
    .await
    .expect("no error")
    .expect("the broadcast");

    trigger.start();
    let goaway = session.draining();
    step("the GOAWAY", kio::wait(|waiter| goaway.poll(waiter)))
        .await
        .expect("a GOAWAY before the session closed");
    // The drain waits for the iroh session, and ends as soon as the client leaves.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), &mut running)
            .await
            .is_err(),
        "the relay stopped before the iroh client left"
    );
    session.abort(moq_net::Error::Cancel);
    step("the relay to stop", running)
        .await
        .expect("the relay task")
        .expect("the relay drains cleanly");
    driving.abort();
    router.shutdown().await.ok();
}
