//! Pull as a forwarder: the relay dials a publisher with the forwarder role.

use std::time::Duration;

use iroh_live::BroadcastTicket;
use iroh_live_node::{
    NodeConfig, Publication,
    test_util::{TestNode, endpoint, eventually, step},
};
use iroh_live_relay::pull::{Client, Pulls};
use moq_relay::cluster::Cluster;
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watcher;
use serial_test::serial;

/// Returns a cluster with a running driver, and nothing else.
fn cluster() -> (Cluster, AbortOnDropHandle<()>) {
    let (cluster, driver) =
        Cluster::new(moq_relay::cluster::Options::new(Default::default())).expect("init cluster");
    let task = tokio::spawn(async move {
        driver.run().await.ok();
    });
    (cluster, AbortOnDropHandle::new(task))
}

/// A pull reads a `Granted` publication, and never a `Peers` one, even one whose set names the relay.
#[tokio::test]
#[serial]
async fn a_pull_reads_granted_publications_and_never_peers_ones() {
    let (cluster, _driver) = cluster();
    let relay = endpoint().await;
    let publisher = TestNode::spawn(NodeConfig::default()).await;
    let cam: Publication = publisher.node.publish("cam").build().expect("publish");
    let secret: Publication = publisher
        .node
        .publish("secret")
        .to_peers([relay.id()])
        .build()
        .expect("publish");

    let pulls = Pulls::new(relay.clone(), cluster);
    let ticket = BroadcastTicket::at(publisher.id(), cam.path().clone());
    let _guard = step(
        "pull the granted path",
        pulls.pull(Client::Unknown, &ticket.to_string(), &ticket),
    )
    .await
    .expect("a granted path pulls as before");
    let ticket = BroadcastTicket::at(publisher.id(), secret.path().clone());
    let pulled = tokio::time::timeout(
        Duration::from_secs(3),
        pulls.pull(Client::Unknown, &ticket.to_string(), &ticket),
    )
    .await;
    assert!(
        !matches!(pulled, Ok(Ok(_))),
        "the relay pulled a `Peers` publication"
    );
    eventually("the publisher sees a forwarder session", || {
        publisher
            .node
            .sessions()
            .get()
            .iter()
            .any(|session| session.peer() == relay.id() && session.request().is_forwarder())
    })
    .await;

    publisher.shutdown().await;
}
