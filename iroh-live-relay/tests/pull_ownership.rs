//! Pull ownership: the relay pulls a ticket only for the peer that owns its path.

mod common;

use common::{cluster, peer_areas, pulls, routed_soon, start_publisher};
use iroh::SecretKey;
use iroh_live::{BroadcastTicket, Publication};
use iroh_live_node::{
    PeerArea,
    test_util::{TestNode, endpoint, step},
};
use iroh_live_relay::pull::{self, Client, Pulls};
use moq_net::Path;
use n0_watcher::Watcher;
use serial_test::serial;

/// A ticket that names another peer's path is refused.
#[tokio::test]
#[serial]
async fn a_pull_of_another_peers_path_is_refused() {
    let (cluster, _driver) = cluster();
    let (victim, _victim_cam, victim_ticket) = start_publisher("cam").await;
    let mallory = SecretKey::generate().public();
    let victim_path = victim_ticket.path().clone();
    let forged = BroadcastTicket::at(mallory, victim_path.clone());
    let requested = forged.to_string();

    let pulls = pulls(endpoint().await, &cluster);
    let err = step(
        "no timeout",
        pulls.pull(Client::Unknown, &requested, &forged),
    )
    .await
    .expect_err("mallory does not own the path");
    assert!(format!("{err:#}").contains("does not own"), "{err:#}");
    assert!(!routed_soon(&cluster.origin, victim_path.as_str()).await);

    victim.shutdown().await;
}

/// A path outside the publisher's own `live/` and room paths is refused, even one that names it.
///
/// The publisher serves each path, so only the ownership check stops the
/// pull. Under a read-only public area such as `demo`, a pull of
/// `demo/<publisher>/x` would otherwise let the publisher announce there.
#[tokio::test]
#[serial]
async fn a_path_outside_the_publishers_own_paths_is_refused() {
    let (cluster, _driver) = cluster();
    let publisher = TestNode::spawn(iroh_live::NodeConfig::default()).await;
    let id = publisher.node.id();
    let pulls = pulls(endpoint().await, &cluster);
    for path in [
        "fleet/robot/cam".to_owned(),
        format!("demo/{id}/x"),
        format!("fleet/{id}/cam"),
        format!("live/{id}"),
    ] {
        let path = Path::new(&path).expect("a path");
        let _served = publisher
            .node
            .publish_at(path.clone())
            .build::<moq_net::broadcast::Producer>()
            .expect("publish");
        let ticket = BroadcastTicket::at(id, path.clone());
        let err = step(
            "no timeout",
            pulls.pull(Client::Unknown, &ticket.to_string(), &ticket),
        )
        .await
        .expect_err("the relay pulls only the publisher's own paths");
        assert!(
            format!("{err:#}").contains("does not own"),
            "{path}: {err:#}"
        );
        assert!(!routed_soon(&cluster.origin, path.as_str()).await, "{path}");
    }

    publisher.shutdown().await;
}

/// A ticket of a path with reserved characters mounts under its string, and routes at its own path.
#[tokio::test]
#[serial]
async fn a_ticket_with_reserved_characters_mounts_once() {
    let (cluster, _driver) = cluster();
    let (publisher, _cam, ticket) = start_publisher("100%").await;
    let path = ticket.path().clone();
    let raw = ticket.to_string();
    assert!(raw.ends_with("/100%25"), "{raw}");

    let pulls = pulls(endpoint().await, &cluster);
    let guard = step("no timeout", pulls.pull(Client::Unknown, &raw, &ticket))
        .await
        .expect("pull");
    // A session that dialed the ticket's URL reads it under the raw string.
    let serving = pull::mounted(&cluster, &raw, &ticket).expect("a ticket the cluster mounts");
    assert!(
        routed_soon(&serving.origin, &raw).await,
        "mounted under {raw}"
    );
    assert!(
        routed_soon(&cluster.origin, path.as_str()).await,
        "at its own path"
    );

    drop(guard);
    publisher.shutdown().await;
}

/// A pull dials the publisher in the media relay role, so it is offered only `Granted` publications.
#[tokio::test]
#[serial]
async fn a_pull_dials_the_publisher_in_the_media_relay_role() {
    let (cluster, _driver) = cluster();
    let (publisher, _cam, ticket) = start_publisher("cam").await;
    let relay = endpoint().await;

    let pulls = pulls(relay.clone(), &cluster);
    let _guard = step(
        "no timeout",
        pulls.pull(Client::Unknown, &ticket.to_string(), &ticket),
    )
    .await
    .expect("pull");
    let sessions = publisher.node.sessions().get();
    let session = sessions
        .iter()
        .find(|session| session.peer() == relay.id())
        .expect("the relay's session");
    assert!(session.request().is_media_relay());

    publisher.shutdown().await;
}

/// A relay with another peer area pulls the spots it gives the publisher there.
///
/// The defaults name no owner for `fleet/<peer>/cam`, so the pull node's
/// claim has to follow the relay's peer areas.
#[tokio::test]
#[serial]
async fn a_relay_with_another_peer_area_pulls_its_spots() {
    let (cluster, _driver) = cluster();
    let fleet: PeerArea = "fleet/{peer}".parse().expect("a peer area");
    let areas = peer_areas().with_area(fleet.clone()).expect("apart");
    let publisher = TestNode::spawn(iroh_live::NodeConfig::default()).await;
    let path = fleet.path_for(publisher.node.id(), "cam").expect("a path");
    let _cam: Publication = publisher
        .node
        .publish_at(path.clone())
        .build()
        .expect("publish");
    let ticket = BroadcastTicket::at(publisher.node.id(), path.clone());

    let pulls = Pulls::new(endpoint().await, cluster.clone(), areas).expect("valid areas");
    let guard = step(
        "no timeout",
        pulls.pull(Client::Unknown, &ticket.to_string(), &ticket),
    )
    .await
    .expect("the relay's peer area gives the publisher the path");
    assert!(routed_soon(&cluster.origin, path.as_str()).await);

    drop(guard);
    publisher.shutdown().await;
}
