//! Pull ownership: the relay pulls a ticket only for the peer that owns its path.

mod common;

use std::time::Duration;

use common::cluster;
use iroh::SecretKey;
use iroh_live::{BroadcastTicket, LivePaths, PathConvention, Publication};
use iroh_live_node::test_util::{TestNode, endpoint, step};
use iroh_live_relay::{
    default_paths,
    pull::{self, Client, Pulls},
};
use moq_net::Path;
use moq_relay::cluster::Cluster;
use n0_watcher::Watcher;
use serial_test::serial;

/// Starts a node that serves `live/<its id>/<name>` while the returned publication lives.
async fn publisher(name: &str) -> (TestNode, Publication) {
    let publisher =
        TestNode::spawn(iroh_live::NodeConfig::default().with_publish_own_paths()).await;
    let publication = publisher.node.publish(name).build().expect("publish");
    (publisher, publication)
}

/// Returns whether `cluster` routes `name` within half a second.
async fn routed(cluster: &Cluster, name: &str) -> bool {
    let consumer = cluster.origin.consume();
    let follow = async {
        consumer
            .follow(name, None)
            .expect("a name")
            .available()
            .await
    };
    tokio::time::timeout(Duration::from_millis(500), follow)
        .await
        .is_ok_and(|found| found.is_ok())
}

/// A ticket that names another peer's path is refused.
#[tokio::test]
#[serial]
async fn a_pull_of_another_peers_path_is_refused() {
    let (cluster, _driver) = cluster();
    let (victim, _victim_cam) = publisher("cam").await;
    let mallory = SecretKey::generate().public();
    let victim_path = LivePaths::default()
        .path_for(victim.node.id(), "cam")
        .expect("a path");
    let forged = BroadcastTicket::at(mallory, victim_path.clone());
    let requested = forged.to_string();

    let pulls =
        Pulls::new(endpoint().await, cluster.clone(), default_paths()).expect("a valid rule");
    let err = step(
        "no timeout",
        pulls.pull(Client::Unknown, &requested, &forged),
    )
    .await
    .expect_err("mallory does not own the path");
    assert!(format!("{err:#}").contains("does not own"), "{err:#}");
    assert!(!routed(&cluster, victim_path.as_str()).await);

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
    let publisher =
        TestNode::spawn(iroh_live::NodeConfig::default().with_publish_own_paths()).await;
    let id = publisher.node.id();
    let pulls =
        Pulls::new(endpoint().await, cluster.clone(), default_paths()).expect("a valid rule");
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
        assert!(!routed(&cluster, path.as_str()).await, "{path}");
    }

    publisher.shutdown().await;
}

/// A ticket of a path with reserved characters mounts under its string, and routes at its own path.
#[tokio::test]
#[serial]
async fn a_ticket_with_reserved_characters_mounts_once() {
    let (cluster, _driver) = cluster();
    let (publisher, _cam) = publisher("100%").await;
    let path = LivePaths::default()
        .path_for(publisher.node.id(), "100%")
        .expect("a path");
    let ticket = BroadcastTicket::at(publisher.node.id(), path.clone());
    let raw = ticket.to_string();
    assert!(raw.ends_with("/100%25"), "{raw}");

    let pulls =
        Pulls::new(endpoint().await, cluster.clone(), default_paths()).expect("a valid rule");
    let guard = step("no timeout", pulls.pull(Client::Unknown, &raw, &ticket))
        .await
        .expect("pull");
    // A session that dialed the ticket's URL reads it under the raw string.
    let serving = pull::mounted(&cluster, &raw, &ticket).expect("a ticket the cluster mounts");
    assert!(routed(&serving, &raw).await, "mounted under {raw}");
    assert!(routed(&cluster, path.as_str()).await, "at its own path");

    drop(guard);
    publisher.shutdown().await;
}

/// A pull dials the publisher as a forwarder, which a publisher offers only its `Granted` publications.
#[tokio::test]
#[serial]
async fn a_pull_dials_the_publisher_as_a_forwarder() {
    let (cluster, _driver) = cluster();
    let (publisher, cam) = publisher("cam").await;
    let relay = endpoint().await;
    let ticket = BroadcastTicket::at(publisher.node.id(), cam.path().clone());

    let pulls = Pulls::new(relay.clone(), cluster, default_paths()).expect("a valid rule");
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
    assert!(session.request().is_forwarder());

    publisher.shutdown().await;
}

/// A relay whose rule has another root pulls the paths that rule gives the publisher.
///
/// `live/eu` lies inside the default convention's domain, where the live
/// paths name no owner, so the pull node's claim has to follow the relay's
/// rule.
#[tokio::test]
#[serial]
async fn a_relay_rooted_elsewhere_pulls_its_own_paths() {
    let (cluster, _driver) = cluster();
    let eu = LivePaths::with_root("live/eu".parse().expect("a prefix"));
    let publisher =
        TestNode::spawn(iroh_live::NodeConfig::default().with_publish_own_paths()).await;
    let path = eu.path_for(publisher.node.id(), "cam").expect("a path");
    let _cam: Publication = publisher
        .node
        .publish_at(path.clone())
        .build()
        .expect("publish");
    let ticket = BroadcastTicket::at(publisher.node.id(), path.clone());

    let pulls = Pulls::new(endpoint().await, cluster.clone(), std::sync::Arc::new(eu))
        .expect("a valid rule");
    let guard = step(
        "no timeout",
        pulls.pull(Client::Unknown, &ticket.to_string(), &ticket),
    )
    .await
    .expect("the relay's rule gives the publisher the path");
    assert!(routed(&cluster, path.as_str()).await);

    drop(guard);
    publisher.shutdown().await;
}
