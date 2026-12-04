//! Tests of peer groups on nodes in one process.

use std::{collections::BTreeSet, time::Duration};

use iroh::EndpointId;
use moq_net::Path;
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

use super::{PeerGroupId, PeerGroupOptions, peer_group_id};
use crate::{
    Audience, ConnectOptions, Error, Grant, NodeConfig, Publication, Reach,
    policy::Open,
    publish::AudienceKind,
    state::SessionKind,
    test_util::{TestNode, eventually, step},
};

/// The root of the test peer group.
const ROOT: &str = "party";

/// How long a test waits to be sure something does not arrive.
const QUIET: Duration = Duration::from_secs(2);

/// Publishes at exactly `path` for `audience`.
fn publish_at(node: &TestNode, path: &str, audience: Audience) -> Result<Publication, Error> {
    node.node.publish_at(path).audience(audience).build()
}

/// Spawns a node that lets every peer do everything.
async fn open_node() -> TestNode {
    TestNode::spawn(NodeConfig::default().with_policy(Open(Grant::everything()))).await
}

#[test]
fn the_same_root_gives_the_same_peer_group_id() {
    let root = Path::new("party").expect("a path");
    assert_eq!(peer_group_id(&root), peer_group_id(&root));
    assert_ne!(
        peer_group_id(&root),
        peer_group_id(&Path::new("party2").expect("a path"))
    );
}

#[tokio::test]
#[traced_test]
async fn overlapping_roots_and_foreign_audiences_are_refused() {
    let node = open_node().await;
    let group = node
        .node
        .peer_group(ROOT, PeerGroupOptions::default())
        .expect("a peer group");
    for root in ["party/room", ""] {
        let err = node
            .node
            .peer_group(root, PeerGroupOptions::default())
            .expect_err("an overlapping root");
        assert!(
            matches!(
                err,
                Error::PeerGroupOverlap { .. } | Error::ReservedPath { .. }
            ),
            "{err:#}"
        );
    }
    let err = publish_at(&node, "party/me/cam", Audience::Granted)
        .expect_err("another audience under the root");
    assert!(matches!(err, Error::NotPeerGroupAudience { .. }), "{err:#}");
    let _cam = publish_at(&node, "party/me/cam", group.audience()).expect("the group's audience");
    let err = publish_at(&node, "elsewhere/cam", group.audience())
        .expect_err("the group's audience outside its root");
    assert!(matches!(err, Error::NotPeerGroupAudience { .. }), "{err:#}");
    let unknown = Audience::PeerGroup(PeerGroupId::from_bytes([1; 32]));
    let err = publish_at(&node, "elsewhere/cam", unknown)
        .expect_err("the audience of an unknown peer group");
    assert!(matches!(err, Error::NotPeerGroupAudience { .. }), "{err:#}");

    let publication =
        publish_at(&node, "party/me/mic", group.audience()).expect("the group's audience");
    let err = publication
        .set_audience(Audience::Granted)
        .expect_err("another audience under the root");
    assert!(matches!(err, Error::NotPeerGroupAudience { .. }), "{err:#}");
    let granted = publish_at(&node, "other/mic", Audience::Granted).expect("publish");
    let err = granted
        .set_audience(group.audience())
        .expect_err("the group's audience outside its root");
    assert!(matches!(err, Error::NotPeerGroupAudience { .. }), "{err:#}");
    {
        let state = node.node.shared.state.lock().expect("poisoned");
        let audiences: Vec<_> = state
            .publications
            .values()
            .filter(|entry| entry.path.as_str().ends_with("mic"))
            .map(|entry| (entry.path.to_string(), entry.audience.clone()))
            .collect();
        assert!(
            audiences
                .iter()
                .all(|(path, audience)| match path.as_str() {
                    "party/me/mic" => matches!(audience, AudienceKind::PeerGroup(..)),
                    _ => *audience == AudienceKind::Granted,
                }),
            "a refused change keeps the audience: {audiences:?}"
        );
    }

    let _taken = publish_at(&node, "other/cam", Audience::Granted).expect("publish");
    let err = node
        .node
        .peer_group("other", PeerGroupOptions::default())
        .expect_err("a publication with another audience under the root");
    assert!(matches!(err, Error::NotPeerGroupAudience { .. }), "{err:#}");
    node.shutdown().await;
}

/// A root that would cross the node's convention is refused, nested ones included.
#[tokio::test]
#[traced_test]
async fn a_root_that_overlaps_the_nodes_convention_is_refused() {
    let node = open_node().await;
    let other = iroh::SecretKey::generate().public();
    for root in [
        "live".to_owned(),
        format!("live/{}", node.id()),
        format!("live/{other}"),
        format!("live/{other}/cam"),
    ] {
        let err = node
            .node
            .peer_group(root.as_str(), PeerGroupOptions::default())
            .expect_err("a root the convention uses");
        assert!(matches!(err, Error::ReservedPath { .. }), "{root}: {err:#}");
    }
    node.node
        .peer_group("livestream", PeerGroupOptions::default())
        .expect("a root beside the convention's");
    node.shutdown().await;

    let fleet = TestNode::spawn(
        NodeConfig::default().with_paths(crate::LivePaths::with_root(
            "fleet/eu".parse().expect("a prefix"),
        )),
    )
    .await;
    for root in ["fleet", "fleet/eu"] {
        let err = fleet
            .node
            .peer_group(root, PeerGroupOptions::default())
            .expect_err("a root the convention uses");
        assert!(matches!(err, Error::ReservedPath { .. }), "{root}: {err:#}");
    }
    fleet
        .node
        .peer_group("live", PeerGroupOptions::default())
        .expect("live is free under another convention");
    fleet.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_second_call_returns_the_peer_group_with_the_same_options_only() {
    let node = open_node().await;
    let group = node
        .node
        .peer_group(ROOT, PeerGroupOptions::default())
        .expect("a peer group");
    let again = node
        .node
        .peer_group(ROOT, PeerGroupOptions::default())
        .expect("the same options");
    assert_eq!(again.id(), group.id());
    let err = node
        .node
        .peer_group(ROOT, PeerGroupOptions::default().with_open_paths())
        .expect_err("other options");
    assert!(matches!(err, Error::PeerGroupExists { .. }), "{err:#}");
    drop((group, again));
    node.node
        .peer_group(ROOT, PeerGroupOptions::default().with_open_paths())
        .expect("other options once the last handle dropped");
    node.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn members_follow_set_members_without_the_own_id() {
    let node = open_node().await;
    let group = node
        .node
        .peer_group(ROOT, PeerGroupOptions::default())
        .expect("a peer group");
    let other = iroh::SecretKey::generate().public();
    group.set_members([node.id(), other]);
    assert_eq!(group.members().get(), BTreeSet::from([other]));
    group.set_members([]);
    assert!(group.members().get().is_empty());
    node.shutdown().await;
}

/// A member reads another member's broadcast, and a node outside the peer group does not.
#[tokio::test]
#[traced_test]
async fn members_read_each_other_and_an_outsider_reads_nothing() {
    let (alice, bob, outsider) = (open_node().await, open_node().await, open_node().await);
    let members: Vec<EndpointId> = vec![alice.id(), bob.id()];
    let mut groups = Vec::new();
    for node in [&alice, &bob] {
        let group = node
            .node
            .peer_group(ROOT, PeerGroupOptions::default())
            .expect("a peer group");
        group.set_members(members.iter().copied());
        groups.push(group);
    }
    let cam: Publication = alice
        .node
        .publish("cam")
        .to_peer_group(&groups[0])
        .build()
        .expect("publish");
    assert_eq!(
        cam.path(),
        &groups[0].path_for(alice.id(), "cam").expect("a path")
    );

    step(
        "bob reads alice's broadcast",
        bob.node.subscribe(cam.path(), Reach::Direct(alice.id())),
    )
    .await
    .expect("subscribe");
    let reached = tokio::time::timeout(
        QUIET,
        outsider
            .node
            .subscribe(cam.path(), Reach::Direct(alice.id())),
    )
    .await;
    assert!(
        !matches!(reached, Ok(Ok(_))),
        "a node outside the peer group read its broadcast"
    );
    for node in [alice, bob, outsider] {
        node.shutdown().await;
    }
}

/// A forwarder dial opens a forwarder session on both sides, apart from the plain one.
#[tokio::test]
#[traced_test]
async fn a_forwarder_dial_opens_a_forwarder_session_on_both_sides() {
    let (a, b) = (open_node().await, open_node().await);
    let options = ConnectOptions::default().with_forwarder(true);
    let forwarder = step("dial as a forwarder", a.node.connect_with(b.id(), options))
        .await
        .expect("connect");
    assert_eq!(forwarder.inner.kind, SessionKind::ForwarderDialed);
    eventually("the peer sees a forwarder session", || {
        b.node
            .sessions()
            .get()
            .iter()
            .filter(|session| session.peer() == a.id())
            .map(|session| session.inner.kind)
            .eq([SessionKind::ForwarderAccepted])
    })
    .await;
    let plain = step("dial plainly", a.node.connect(b.id()))
        .await
        .expect("connect");
    assert_eq!(plain.inner.kind, SessionKind::Plain, "a separate session");
    a.shutdown().await;
    b.shutdown().await;
}
