//! Tests of peer groups on nodes in one process.

use std::{collections::BTreeSet, time::Duration};

use iroh::EndpointId;
use moq_net::{Prefix, Prefixes, auth};
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

use super::{PeerGroup, PeerGroupId, PeerGroupOptions};
use crate::{
    Audience, Error, Grant, NodeConfig, Publication, Reach,
    policy::Open,
    publish::AudienceKind,
    test_util::{TestNode, eventually, step},
};

/// The root of the test peer group.
const ROOT: &str = "party";

/// Publishes at exactly `path` for `audience`.
fn publish_at(node: &TestNode, path: &str, audience: Audience) -> Result<Publication, Error> {
    node.node.publish_at(path).audience(audience).build()
}

/// Spawns a node that lets every peer do everything.
async fn open_node() -> TestNode {
    TestNode::spawn(NodeConfig::default().with_policy(Open(Grant::everything()))).await
}

/// Creates the peer group at [`ROOT`] on each of `nodes`, with all of them as members.
fn peer_groups(nodes: &[&TestNode]) -> Vec<PeerGroup> {
    let members: Vec<EndpointId> = nodes.iter().map(|node| node.id()).collect();
    nodes
        .iter()
        .map(|node| {
            let group = node
                .node
                .peer_group(ROOT, PeerGroupOptions::default())
                .expect("a peer group");
            group.set_members(members.iter().copied());
            group
        })
        .collect()
}

/// Returns the moq grant `node` applies to its newest session with `peer`, once it has one.
fn link_grant(node: &TestNode, peer: EndpointId) -> Option<auth::Grant> {
    let session = node
        .node
        .sessions()
        .get()
        .into_iter()
        .rfind(|session| session.peer() == peer)?;
    let state = node.node.shared.state.lock().expect("poisoned");
    let link = state.links.get(&session.inner.link)?;
    Some(state.link_grant(session.inner.link, link))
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
    let unknown = Audience::PeerGroup(PeerGroupId(u64::MAX));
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
async fn a_second_peer_group_at_a_root_is_refused_while_the_first_lives() {
    let node = open_node().await;
    let group = node
        .node
        .peer_group(ROOT, PeerGroupOptions::default())
        .expect("a peer group");
    let err = node
        .node
        .peer_group(ROOT, PeerGroupOptions::default())
        .expect_err("the root is taken");
    assert!(matches!(err, Error::PeerGroupExists { .. }), "{err:#}");
    let first = group.id();
    drop(group);
    let again = node
        .node
        .peer_group(ROOT, PeerGroupOptions::default().with_open_paths())
        .expect("the root is free once the last handle dropped");
    assert_ne!(again.id(), first, "a new peer group takes a new id");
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
    let members = || {
        let state = node.node.shared.state.lock().expect("poisoned");
        state.peer_groups[&group.id()].members.clone()
    };
    group.set_members([node.id(), other]);
    assert_eq!(members(), BTreeSet::from([other]));
    group.set_members([]);
    assert!(members().is_empty());
    node.shutdown().await;
}

/// A member reads another member's broadcast, and a node outside the peer group is never offered it.
#[tokio::test]
#[traced_test]
async fn members_read_each_other_and_an_outsider_reads_nothing() {
    let (alice, bob, outsider) = (open_node().await, open_node().await, open_node().await);
    let groups = peer_groups(&[&alice, &bob]);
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
    step("the outsider connects", outsider.node.connect(alice.id()))
        .await
        .expect("connect");
    eventually("alice registers the outsider's session", || {
        link_grant(&alice, outsider.id()).is_some()
    })
    .await;
    let grant = link_grant(&alice, outsider.id()).expect("a grant");
    assert!(
        !grant.subscribe.matches(cam.path().as_str()),
        "alice offers the outsider the peer group's broadcast"
    );
    for node in [alice, bob, outsider] {
        node.shutdown().await;
    }
}

/// A member may not announce a path in another member's name, even where the policy lets it publish.
///
/// The node's policy lets every peer publish anywhere under the root, and the
/// peer group still keeps each member to its own paths there.
#[tokio::test]
#[traced_test]
async fn a_forging_member_never_answers_a_read_of_another_member() {
    let mut grant = Grant::everything();
    grant.publish = Prefixes::from(ROOT.parse::<Prefix>().expect("a prefix"));
    let party_node = || TestNode::spawn(NodeConfig::default().with_policy(Open(grant.clone())));
    let (alice, bob, carol) = (party_node().await, party_node().await, party_node().await);
    let groups = peer_groups(&[&alice, &bob, &carol]);
    let path = groups[2].path_for(bob.id(), "cam").expect("a path");
    let _forged: Publication = carol
        .node
        .publish_at(&path)
        .to_peer_group(&groups[2])
        .build()
        .expect("carol publishes at bob's path");
    let err = step(
        "alice refuses carol's forged path",
        alice.node.subscribe(&path, Reach::Direct(carol.id())),
    )
    .await
    .expect_err("carol may not announce bob's path to alice");
    assert!(matches!(err, Error::NotGranted { .. }), "{err:#}");

    let _cam: Publication = bob
        .node
        .publish("cam")
        .to_peer_group(&groups[1])
        .build()
        .expect("publish");
    let read = step(
        "alice reads bob's broadcast",
        alice.node.subscribe(&path, Reach::Direct(bob.id())),
    )
    .await
    .expect("subscribe");
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));
    for node in [alice, bob, carol] {
        node.shutdown().await;
    }
}

/// A read pinned to a member never resolves another member's forgery, even where a policy grant above the root lets it into the table.
///
/// The table routes the forgery, which came first, so the read waits until
/// it goes. A read of the table's route would resolve the forgery at once.
#[tokio::test]
#[traced_test]
async fn a_read_of_a_member_never_resolves_a_forged_route() {
    let (alice, bob, carol) = (open_node().await, open_node().await, open_node().await);
    let groups = peer_groups(&[&alice, &bob, &carol]);
    let path = groups[2].path_for(bob.id(), "cam").expect("a path");
    let forged: Publication = carol
        .node
        .publish_at(&path)
        .to_peer_group(&groups[2])
        .build()
        .expect("carol publishes at bob's path");
    step(
        "alice's table routes carol's forgery",
        alice.node.subscribe(&path, Reach::Direct(carol.id())),
    )
    .await
    .expect("subscribe");
    let err = step(
        "alice reads the path from relays",
        alice.node.subscribe(&path, Reach::Relays),
    )
    .await
    .expect_err("no media relay carries a peer group's broadcast");
    assert!(matches!(err, Error::NoRoute { .. }), "{err:#}");

    let _cam: Publication = bob
        .node
        .publish("cam")
        .to_peer_group(&groups[1])
        .build()
        .expect("publish");
    let read = {
        let read = alice.node.subscribe(&path, Reach::Both(bob.id()));
        let mut read = std::pin::pin!(read);
        // Long enough for bob's announcement to reach alice, and for a read
        // of the table's route to resolve the forgery.
        let early = tokio::time::timeout(Duration::from_secs(1), &mut read).await;
        assert!(
            early.is_err(),
            "the read resolved while carol's forgery is routed"
        );
        drop(forged);
        step("alice reads bob's broadcast", read)
            .await
            .expect("subscribe")
    };
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));
    for node in [alice, bob, carol] {
        node.shutdown().await;
    }
}

/// A forwarder node's sessions are forwarder sessions, which a peer offers no peer group publication.
#[tokio::test]
#[traced_test]
async fn a_forwarder_node_is_never_offered_a_peer_group_publication() {
    let forwarder = TestNode::spawn(
        NodeConfig::default()
            .with_forwarder()
            .with_policy(Open(Grant::everything())),
    )
    .await;
    let publisher = open_node().await;
    let groups = peer_groups(&[&forwarder, &publisher]);
    let cam: Publication = publisher
        .node
        .publish("cam")
        .to_peer_group(&groups[1])
        .build()
        .expect("publish");
    step(
        "dial as a forwarder",
        forwarder.node.connect(publisher.id()),
    )
    .await
    .expect("connect");
    eventually("the publisher registers the forwarder's session", || {
        link_grant(&publisher, forwarder.id()).is_some()
    })
    .await;
    let session = publisher
        .node
        .sessions()
        .get()
        .into_iter()
        .find(|session| session.peer() == forwarder.id())
        .expect("the forwarder's session");
    assert!(session.request().is_forwarder());
    let grant = link_grant(&publisher, forwarder.id()).expect("a grant");
    assert!(
        !grant.subscribe.matches(cam.path().as_str()),
        "the publisher offers a forwarder a member's broadcast"
    );
    forwarder.shutdown().await;
    publisher.shutdown().await;
}
