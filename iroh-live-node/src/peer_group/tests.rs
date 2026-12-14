//! Tests of peer groups on nodes in one process.

use std::{collections::BTreeSet, time::Duration};

use iroh::{EndpointId, SecretKey};
use moq_net::{Prefix, Prefixes, auth};
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

use super::{PeerGroup, PeerGroupId};
use crate::{
    Audience, Error, Grant, NodeConfig, Publication, Reach,
    policy::Open,
    publish::AudienceKind,
    test_util::{TestNode, eventually, step},
};

/// The root of the test peer group.
const ROOT: &str = "party";

#[tokio::test]
async fn another_nodes_peer_group_is_refused() {
    let (a, b) = (open_node().await, open_node().await);
    let group_a = a.node.peer_group(ROOT).unwrap();
    let group_b = b.node.peer_group(ROOT).unwrap();
    group_a.set_members([SecretKey::generate().public()]);
    group_b.set_members([SecretKey::generate().public()]);
    assert_ne!(group_a.id(), group_b.id());
    let result = a
        .node
        .publish("cam")
        .to_peer_group(&group_b)
        .build::<moq_net::broadcast::Producer>();
    assert!(
        matches!(result, Err(Error::PeerGroupMismatch { .. })),
        "{result:?}"
    );
    let path = group_a.path_for(a.id(), "cam").unwrap();
    let result = publish_at(&a, path.as_str(), group_b.audience());
    assert!(
        matches!(result, Err(Error::PeerGroupMismatch { .. })),
        "{result:?}"
    );
    let cam = publish_at(&a, path.as_str(), group_a.audience()).unwrap();
    let err = cam.set_audience(group_b.audience()).unwrap_err();
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
}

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
            let group = node.node.peer_group(ROOT).expect("a peer group");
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
    Some(state.link_grant(link))
}

#[tokio::test]
#[traced_test]
async fn overlapping_roots_and_foreign_audiences_are_refused() {
    let node = open_node().await;
    let group = node.node.peer_group(ROOT).expect("a peer group");
    for root in ["party/room", ""] {
        let err = node.node.peer_group(root).expect_err("an overlapping root");
        assert!(
            matches!(err, Error::RootOverlap { .. } | Error::InvalidPath { .. }),
            "{err:#}"
        );
    }
    let err = publish_at(&node, "party/me/cam", Audience::Granted)
        .expect_err("another audience under the root");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
    let _cam = publish_at(&node, "party/me/cam", group.audience()).expect("the group's audience");
    let err = publish_at(&node, "elsewhere/cam", group.audience())
        .expect_err("the group's audience outside its root");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
    let unknown = Audience::PeerGroup(PeerGroupId(u64::MAX));
    let err = publish_at(&node, "elsewhere/cam", unknown)
        .expect_err("the audience of an unknown peer group");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");

    let publication =
        publish_at(&node, "party/me/mic", group.audience()).expect("the group's audience");
    let err = publication
        .set_audience(Audience::Granted)
        .expect_err("another audience under the root");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
    let granted = publish_at(&node, "other/mic", Audience::Granted).expect("publish");
    let err = granted
        .set_audience(group.audience())
        .expect_err("the group's audience outside its root");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
    {
        let state = node.node.shared.state.lock().expect("poisoned");
        let audiences: Vec<_> = state
            .publications
            .values()
            .filter(|entry| entry.path.as_str().ends_with("mic"))
            .map(|entry| {
                (
                    entry.path.to_string(),
                    entry.peer_group,
                    entry.audience.clone(),
                )
            })
            .collect();
        assert!(
            audiences
                .iter()
                .all(|(path, peer_group, audience)| match path.as_str() {
                    "party/me/mic" => *peer_group == Some(group.id()),
                    _ => *audience == AudienceKind::Granted,
                }),
            "a refused change keeps the audience: {audiences:?}"
        );
    }

    let _taken = publish_at(&node, "other/cam", Audience::Granted).expect("publish");
    let err = node
        .node
        .peer_group("other")
        .expect_err("a publication with another audience under the root");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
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
            .peer_group(root.as_str())
            .expect_err("a root the convention uses");
        assert!(matches!(err, Error::RootOverlap { .. }), "{root}: {err:#}");
    }
    node.node
        .peer_group("livestream")
        .expect("a root beside the convention's");
    node.shutdown().await;

    let fleet = TestNode::spawn(
        NodeConfig::default()
            .with_paths(crate::LivePaths::with_root(
                "fleet/eu".parse().expect("a prefix"),
            ))
            .expect("a valid convention"),
    )
    .await;
    for root in ["fleet", "fleet/eu"] {
        let err = fleet
            .node
            .peer_group(root)
            .expect_err("a root the convention uses");
        assert!(matches!(err, Error::RootOverlap { .. }), "{root}: {err:#}");
    }
    fleet
        .node
        .peer_group("live")
        .expect("live is free under another convention");
    fleet.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_second_peer_group_at_a_root_is_refused_while_the_first_lives() {
    let node = open_node().await;
    let group = node.node.peer_group(ROOT).expect("a peer group");
    let err = node.node.peer_group(ROOT).expect_err("the root is taken");
    assert!(matches!(err, Error::PeerGroupExists { .. }), "{err:#}");
    let first = group.id();
    drop(group);
    let again = node
        .node
        .peer_group(ROOT)
        .expect("the root is free once the last handle dropped");
    assert_ne!(again.id(), first, "a new peer group takes a new id");
    node.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn members_follow_set_members_without_the_own_id() {
    let node = open_node().await;
    let group = node.node.peer_group(ROOT).expect("a peer group");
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

/// Members share a path beside the root through a policy grant, and stay kept to their own paths under it.
#[tokio::test]
#[traced_test]
async fn members_share_a_path_beside_the_root_through_the_policy() {
    let grant = Grant::subscribe_only()
        .with_publish_prefix("board")
        .expect("a prefix");
    let party_node = || TestNode::spawn(NodeConfig::default().with_policy(Open(grant.clone())));
    let (alice, bob, carol) = (party_node().await, party_node().await, party_node().await);
    let groups = peer_groups(&[&alice, &bob, &carol]);
    let members = [alice.id(), bob.id(), carol.id()];
    let _boards: Vec<Publication> = [&bob, &carol]
        .into_iter()
        .map(|node| {
            publish_at(node, "board", Audience::peers(members)).expect("a member takes the board")
        })
        .collect();
    let read = step(
        "alice reads the board",
        alice.node.subscribe("board", Reach::Direct(carol.id())),
    )
    .await
    .expect("subscribe");
    let publisher = read.session().map(|session| session.peer());
    assert!(publisher == Some(bob.id()) || publisher == Some(carol.id()));
    for (member, other) in [(&bob, &carol), (&carol, &bob)] {
        step("alice connects", alice.node.connect(member.id()))
            .await
            .expect("connect");
        eventually("alice registers the session", || {
            link_grant(&alice, member.id()).is_some()
        })
        .await;
        let grant = link_grant(&alice, member.id()).expect("a grant");
        let path = |of: &TestNode| groups[0].path_for(of.id(), "cam").expect("a path");
        assert!(grant.publish.matches("board"));
        assert!(grant.publish.matches(path(member).as_str()));
        assert!(
            !grant.publish.matches(path(other).as_str()),
            "the shared path widens nothing under the root"
        );
    }
    for node in [alice, bob, carol] {
        node.shutdown().await;
    }
}

/// A policy grant above a peer group's root never lets a member announce another member's path.
#[tokio::test]
#[traced_test]
async fn a_grant_above_the_root_never_lets_a_member_forge_another() {
    for (root, above) in [(ROOT, ""), ("rooms/party", "rooms")] {
        let mut grant = Grant::everything();
        grant.publish = match above {
            "" => Prefixes::all(),
            above => Prefixes::from(above.parse::<Prefix>().expect("a prefix")),
        };
        let party_node = || TestNode::spawn(NodeConfig::default().with_policy(Open(grant.clone())));
        let (alice, bob, carol) = (party_node().await, party_node().await, party_node().await);
        let groups: Vec<PeerGroup> = [&alice, &bob, &carol]
            .iter()
            .map(|node| {
                let group = node.node.peer_group(root).expect("a peer group");
                group.set_members([alice.id(), bob.id(), carol.id()]);
                group
            })
            .collect();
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
        assert!(
            matches!(err, Error::NotGranted { .. }),
            "{above:?}: {err:#}"
        );
        let carols = link_grant(&alice, carol.id()).expect("a grant");
        assert!(!carols.publish.matches(path.as_str()), "{above:?}");
        let own = groups[0].path_for(carol.id(), "cam").expect("a path");
        assert!(carols.publish.matches(own.as_str()), "{above:?}");
        let err = step(
            "alice reads the path from relays",
            alice.node.subscribe(&path, Reach::Relays),
        )
        .await
        .expect_err("no media relay carries a peer group's broadcast");
        assert!(matches!(err, Error::NoRoute { .. }), "{err:#}");
        for node in [alice, bob, carol] {
            node.shutdown().await;
        }
    }
}

/// A read pinned to a member never resolves another route at the member's path, such as this node's own.
///
/// The table routes this node's publication, which came first, yet the read
/// resolves over the member's session.
#[tokio::test]
#[traced_test]
async fn a_read_of_a_member_never_resolves_another_route() {
    let (alice, bob) = (open_node().await, open_node().await);
    let groups = peer_groups(&[&alice, &bob]);
    let path = groups[0].path_for(bob.id(), "cam").expect("a path");
    let _local: Publication = alice
        .node
        .publish_at(&path)
        .to_peer_group(&groups[0])
        .build()
        .expect("alice publishes at bob's path");
    step("alice's table routes her own publication", async {
        while alice
            .node
            .origin()
            .request(path.as_str(), None)
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let _cam: Publication = bob
        .node
        .publish("cam")
        .to_peer_group(&groups[1])
        .build()
        .expect("publish");
    let read = step(
        "alice reads bob's broadcast",
        alice.node.subscribe(&path, Reach::Both(bob.id())),
    )
    .await
    .expect("subscribe");
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));
    for node in [alice, bob] {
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
