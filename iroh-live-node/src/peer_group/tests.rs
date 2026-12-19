//! Tests of peer groups on nodes in one process.

use std::{collections::BTreeSet, time::Duration};

use iroh::{EndpointId, SecretKey};
use moq_net::{Prefix, Prefixes, auth};
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

use super::{PeerGroup, PeerGroupId};
use crate::{
    Audience, Error, Grant, LinkKind, MediaRelayConfig, MediaRelayLink, MediaRelayStatus,
    NodeConfig, Publication, Via,
    policy::Open,
    publish::ResolvedAudience,
    test_util::{TestNode, eventually, routed, step, with_groups},
};

/// The root of the test peer group, in the group's peer area that [`with_groups`] declares.
const ROOT: &str = "groups/party";

/// Spawns a node that declares `groups/{group}/{peer}`, whose policy lets every peer read everything and publish at its spot in `live`.
async fn open() -> TestNode {
    spawn(Grant::publish_under(prefix("live"))).await
}

/// Spawns a node that declares `groups/{group}/{peer}`, whose policy grants every peer `grant`.
async fn spawn(grant: Grant) -> TestNode {
    TestNode::spawn(with_groups(NodeConfig::default().with_policy(Open(grant)))).await
}

/// Parses `text` as a prefix.
fn prefix(text: &str) -> Prefix {
    text.parse().expect("a prefix")
}

#[tokio::test]
async fn another_nodes_peer_group_is_refused() {
    let (a, b) = (open().await, open().await);
    let group_a = a.node.peer_group(ROOT).unwrap();
    let group_b = b.node.peer_group(ROOT).unwrap();
    group_a.set_members([SecretKey::generate().public()]);
    group_b.set_members([SecretKey::generate().public()]);
    assert_ne!(group_a.id(), group_b.id());
    let result = a
        .node
        .publish("cam")
        .in_peer_group(&group_b)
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

#[tokio::test]
#[traced_test]
async fn a_pending_relay_read_ends_with_its_peer_group() {
    use std::future::IntoFuture;
    let (a, relay, other) = (open().await, open().await, open().await);
    let group = a.node.peer_group(ROOT).unwrap();
    let owner = SecretKey::generate().public();
    group.set_members([owner]);
    let path = group.path_for(owner, "cam").unwrap();
    let _trusted = attach_trusted(&a, &relay);
    let _other = attach(&a, &other);
    let mut read = a.node.subscribe(&path).via(Via::Relays).into_future();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut read)
            .await
            .is_err()
    );
    drop(group);
    // The read was made under the peer group, so it ends with it.
    let _cam = publish_at(&other, path.as_str(), Audience::Granted).unwrap();
    let result = step("the read ends with its peer group", read).await;
    assert!(matches!(result, Err(Error::NoRoute { .. })), "{result:?}");
}

/// A read that waits as a peer group comes to cover its path keeps waiting, is then served under the group's rules, and ends with the group.
#[tokio::test]
#[traced_test]
async fn a_pending_read_is_served_under_a_peer_group_that_comes_to_cover_its_path() {
    use std::future::IntoFuture;
    let (a, other) = (open().await, open().await);
    let trusted = attach_trusted(&a, &other);
    let (member, outsider) = (
        SecretKey::generate().public(),
        SecretKey::generate().public(),
    );
    let paths = [member, outsider].map(|peer| format!("{ROOT}/{peer}/cam"));
    // Where no peer group lives, the owner cannot be reached, and the read
    // waits briefly for a trusted media relay.
    let [mut member_read, mut outsider_read] = paths
        .clone()
        .map(|path| a.node.subscribe(path).into_future());
    for read in [&mut member_read, &mut outsider_read] {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), read)
                .await
                .is_err()
        );
    }
    let group = a.node.peer_group(ROOT).unwrap();
    group.set_members([member]);
    let _cams: Vec<_> = paths
        .iter()
        .map(|path| publish_at(&other, path, Audience::Granted).unwrap())
        .collect();
    let read = step("the trusted relay serves the member's path", member_read)
        .await
        .expect("subscribe");
    assert_eq!(
        read.serving_link().map(|serving| serving.id),
        Some(trusted.id())
    );
    let result = step("the read of the outsider's path fails", outsider_read).await;
    assert!(result.is_err(), "a media relay served a non-member's path");
    drop(group);
    tokio::time::timeout(Duration::from_millis(500), read.closed())
        .await
        .expect("the read ended with the peer group it was served under");
}

/// A read served before a peer group forms at its path ends once the group does not list its publisher.
///
/// Such a read holds no token of the group, so only the link check that the
/// group's creation and member changes trigger can end it.
#[tokio::test]
#[traced_test]
async fn a_read_served_before_its_peer_group_forms_ends_without_its_publisher() {
    let (alice, bob, relay) = (open().await, open().await, open().await);
    let bob_group = bob.node.peer_group(ROOT).expect("a peer group");
    bob_group.set_members([alice.id(), bob.id()]);
    let cam: Publication = bob_group.publish("cam").build().expect("publish");
    let member_path = cam.path().clone();
    let outsider = SecretKey::generate().public();
    let outsider_path = format!("{ROOT}/{outsider}/cam");
    let _forged = publish_at(&relay, &outsider_path, Audience::Granted).expect("publish");
    let trusted = attach_trusted(&alice, &relay);

    // No peer group lives on alice yet, so the trusted media relay may serve
    // the outsider's spot.
    let outsider_read = step(
        "the trusted relay serves the outsider's path",
        alice.node.subscribe(&outsider_path),
    )
    .await
    .expect("subscribe");
    assert_eq!(
        outsider_read.serving_link().map(|serving| serving.id),
        Some(trusted.id())
    );
    let member_read = step(
        "alice reads bob's broadcast",
        alice.node.subscribe(&member_path),
    )
    .await
    .expect("subscribe");
    assert_eq!(
        member_read.session().map(|session| session.peer()),
        Some(bob.id())
    );

    let group = alice.node.peer_group(ROOT).expect("a peer group");
    group.set_members([bob.id()]);
    tokio::time::timeout(Duration::from_millis(500), outsider_read.closed())
        .await
        .expect("the outsider's read ended at once");
    assert!(
        outsider_read.broadcast().is_closed(),
        "the read still hands out the relay's broadcast"
    );
    // The group starts with no members, so bob's read ends if its link check
    // ran before `set_members` listed him.
    let ended = tokio::time::timeout(Duration::from_millis(250), member_read.closed())
        .await
        .is_ok();
    let served = member_read
        .session()
        .is_some_and(|session| session.peer() == bob.id())
        || member_read
            .serving_link()
            .is_some_and(|serving| serving.id == trusted.id());
    assert!(ended || served, "bob's read is open but nothing serves it");

    drop(group);
    let between = step(
        "alice reads bob's broadcast between the peer groups",
        alice.node.subscribe(&member_path),
    )
    .await
    .expect("subscribe");
    let group = alice.node.peer_group(ROOT).expect("a peer group");
    group.set_members([outsider]);
    tokio::time::timeout(Duration::from_millis(500), between.closed())
        .await
        .expect("the read of a non-member ended at once");
    assert!(between.broadcast().is_closed());
    for node in [alice, bob, relay] {
        node.shutdown().await;
    }
}

/// After a panic poisons the node's lock, narrowing a peer group or a publication removes it instead of panicking.
#[tokio::test]
async fn a_poisoned_lock_ends_the_peer_group_and_withdraws_the_publication() {
    let a = open().await;
    let group = a.node.peer_group(ROOT).expect("a peer group");
    let cam: Publication = a.node.publish("cam").build().expect("publish");
    let shared = a.node.shared.clone();
    std::thread::spawn(move || {
        let _state = shared.state.lock();
        panic!("poisons the node's lock");
    })
    .join()
    .expect_err("the thread panicked");

    group.set_members([SecretKey::generate().public()]);
    cam.set_audience(Audience::Granted).expect("set_audience");
    let state = a
        .node
        .shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(!state.peer_groups.contains_key(&group.id()));
    drop(state);
    assert!(cam.is_withdrawn());
}

/// A read of an own peer group publication stays open while the group lives, and ends at once with it.
#[tokio::test]
async fn a_read_of_an_own_peer_group_publication_ends_with_the_group() {
    let a = open().await;
    let group = a.node.peer_group(ROOT).unwrap();
    let publication: Publication = a.node.publish("cam").in_peer_group(&group).build().unwrap();
    let sub = a.node.subscribe(publication.path().clone()).await.unwrap();
    let ended = tokio::time::timeout(Duration::from_millis(250), sub.closed()).await;
    assert!(!publication.is_withdrawn());
    assert!(
        ended.is_err(),
        "own read ended with the publication and group alive"
    );
    drop(group);
    tokio::time::timeout(Duration::from_millis(500), sub.closed())
        .await
        .expect("the read ended at once");
}

/// Publishes at exactly `path` for `audience`.
fn publish_at(node: &TestNode, path: &str, audience: Audience) -> Result<Publication, Error> {
    node.node.publish_at(path).audience(audience).build()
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

/// Creates the peer groups of `reader` and `member`, and publishes `member`'s broadcast `cam` there.
///
/// Returns the peer groups, the reader's first, and the path of the broadcast.
fn member_cam(
    reader: &TestNode,
    member: &TestNode,
) -> (Vec<PeerGroup>, moq_net::Path, Publication) {
    let groups = peer_groups(&[reader, member]);
    let cam: Publication = member
        .node
        .publish("cam")
        .in_peer_group(&groups[1])
        .build()
        .expect("publish");
    let path = cam.path().clone();
    (groups, path, cam)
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
async fn nested_roots_and_foreign_audiences_are_refused() {
    let node = open().await;
    let group = node.node.peer_group(ROOT).expect("a peer group");
    for root in ["groups/party/room", ""] {
        let err = node
            .node
            .peer_group(root)
            .expect_err("a root beneath a root");
        assert!(
            matches!(
                err,
                Error::NotAGroupPeerArea { .. } | Error::InvalidPath { .. }
            ),
            "{err:#}"
        );
    }
    let err = publish_at(&node, "groups/party/me/cam", Audience::Granted)
        .expect_err("another audience under the root");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
    let _cam =
        publish_at(&node, "groups/party/me/cam", group.audience()).expect("the group's audience");
    let err = publish_at(&node, "elsewhere/cam", group.audience())
        .expect_err("the group's audience outside its root");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
    let unknown = Audience::PeerGroup(PeerGroupId(u64::MAX));
    let err = publish_at(&node, "elsewhere/cam", unknown)
        .expect_err("the audience of an unknown peer group");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");

    let publication =
        publish_at(&node, "groups/party/me/mic", group.audience()).expect("the group's audience");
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
                    "groups/party/me/mic" => *peer_group == Some(group.id()),
                    _ => *audience == ResolvedAudience::Granted,
                }),
            "a refused change keeps the audience: {audiences:?}"
        );
    }

    let _taken = publish_at(&node, "groups/other/cam", Audience::Granted).expect("publish");
    let err = node
        .node
        .peer_group("groups/other")
        .expect_err("a publication with another audience under the root");
    assert!(matches!(err, Error::PeerGroupMismatch { .. }), "{err:#}");
    node.shutdown().await;
}

/// A peer group lives only at the root of a group's peer area.
#[tokio::test]
#[traced_test]
async fn a_root_outside_a_groups_peer_area_is_refused() {
    let node = open().await;
    let other = iroh::SecretKey::generate().public();
    for root in [
        "live".to_owned(),
        format!("live/{}", node.id()),
        format!("live/{other}"),
        format!("live/{other}/cam"),
        "livestream".to_owned(),
        "party".to_owned(),
        "groups".to_owned(),
        format!("{ROOT}/{other}"),
    ] {
        let err = node
            .node
            .peer_group(root.as_str())
            .expect_err("not a group's peer area");
        assert!(
            matches!(err, Error::NotAGroupPeerArea { .. }),
            "{root}: {err:#}"
        );
    }
    node.node
        .peer_group("groups/livestream")
        .expect("a group's peer area");
    node.shutdown().await;

    // A node declares no group's peer area by default.
    let plain = TestNode::open().await;
    for root in ["rooms/abc", ROOT] {
        let err = plain.node.peer_group(root).expect_err("nothing declared");
        assert!(
            matches!(err, Error::NotAGroupPeerArea { .. }),
            "{root}: {err:#}"
        );
    }
    plain.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn a_second_peer_group_at_a_root_is_refused_while_the_first_lives() {
    let node = open().await;
    let group = node.node.peer_group(ROOT).expect("a peer group");
    let err = node.node.peer_group(ROOT).expect_err("the root is taken");
    assert!(matches!(err, Error::RootOverlap { .. }), "{err:#}");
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
    let node = open().await;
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
    let (alice, bob, outsider) = (open().await, open().await, open().await);
    let (groups, path, cam) = member_cam(&bob, &alice);
    assert_eq!(path, groups[1].path_for(alice.id(), "cam").expect("a path"));

    step("bob reads alice's broadcast", bob.node.subscribe(&path))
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
/// peer group still keeps each member to its spot there.
#[tokio::test]
#[traced_test]
async fn a_forging_member_never_answers_a_read_of_another_member() {
    let grant = Grant::publish_under(prefix(ROOT));
    let (alice, bob, carol) = (
        spawn(grant.clone()).await,
        spawn(grant.clone()).await,
        spawn(grant).await,
    );
    let groups = peer_groups(&[&alice, &bob, &carol]);
    let path = groups[2].path_for(bob.id(), "cam").expect("a path");
    let _forged: Publication = carol
        .node
        .publish_at(&path)
        .in_peer_group(&groups[2])
        .build()
        .expect("carol publishes at bob's path");
    let err = step(
        "alice refuses carol's forged path",
        alice.node.subscribe(&path).from(carol.id()),
    )
    .await
    .expect_err("carol may not announce bob's path to alice");
    assert!(matches!(err, Error::PublisherMismatch { .. }), "{err:#}");

    let _cam: Publication = bob
        .node
        .publish("cam")
        .in_peer_group(&groups[1])
        .build()
        .expect("publish");
    let read = step("alice reads bob's broadcast", alice.node.subscribe(&path))
        .await
        .expect("subscribe");
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));
    for node in [alice, bob, carol] {
        node.shutdown().await;
    }
}

/// Members share a path beside the root through a policy grant, and stay kept to their spots under it.
#[tokio::test]
#[traced_test]
async fn members_share_a_path_beside_the_root_through_the_policy() {
    let grant = Grant::subscribe_only()
        .with_publish_prefix("board")
        .expect("a prefix");
    let (alice, bob, carol) = (
        spawn(grant.clone()).await,
        spawn(grant.clone()).await,
        spawn(grant).await,
    );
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
        alice.node.subscribe("board").from(carol.id()),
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

/// A policy grant above a group's peer area is refused, so no member reaches another's spot through it.
#[tokio::test]
#[traced_test]
async fn a_grant_above_a_groups_peer_area_is_refused() {
    for above in [Prefixes::all(), Prefixes::from(prefix("groups"))] {
        let grant = Grant::publish_under(above.clone());
        let (alice, carol) = (spawn(grant.clone()).await, spawn(grant).await);
        let _groups = peer_groups(&[&alice, &carol]);
        let err = step("alice dials carol", alice.node.connect(carol.id()))
            .await
            .expect_err("a grant above a peer area");
        assert!(matches!(err, Error::Rejected { .. }), "{above:?}: {err:#}");
        assert!(
            link_grant(&alice, carol.id()).is_none(),
            "{above:?}: a session runs on the refused grant"
        );
        for node in [alice, carol] {
            node.shutdown().await;
        }
    }
}

/// While a peer group lives, a policy grant of its root gives a non-member nothing, and its announcement never enters the table.
#[tokio::test]
#[traced_test]
async fn a_non_members_announcement_never_enters_a_live_groups_area() {
    let grant = Grant::publish_under(prefix(ROOT));
    let (bob, mallory) = (spawn(grant.clone()).await, spawn(grant).await);
    let group = bob.node.peer_group(ROOT).expect("a peer group");
    group.set_members([SecretKey::generate().public()]);
    let path = format!("{ROOT}/{}/cam", mallory.id());
    let _cam = publish_at(&mallory, &path, Audience::Granted).expect("publish");
    step("mallory dials bob", mallory.node.connect(bob.id()))
        .await
        .expect("connect");
    eventually("bob registers mallory's session", || {
        link_grant(&bob, mallory.id()).is_some()
    })
    .await;
    let grant = link_grant(&bob, mallory.id()).expect("a grant");
    assert!(!grant.publish.matches(&path), "{grant:?}");
    let table = bob.node.route_table();
    let request =
        tokio::time::timeout(Duration::from_millis(500), table.request(&path, None)).await;
    assert!(
        !matches!(request, Ok(Ok(_))),
        "a non-member's announcement entered the table"
    );

    // Once the peer group ends, the area's root grants mallory her spot again.
    drop(group);
    eventually("bob grants mallory her spot", || {
        link_grant(&bob, mallory.id()).is_some_and(|grant| grant.publish.matches(&path))
    })
    .await;
    routed(&bob.node, &path).await;
    for node in [bob, mallory] {
        node.shutdown().await;
    }
}

/// A read of a non-member's path under a live peer group claims nothing for it.
#[tokio::test]
#[traced_test]
async fn a_from_read_of_a_non_member_claims_nothing_under_a_live_group() {
    let (bob, mallory) = (
        spawn(Grant::subscribe_only()).await,
        spawn(Grant::subscribe_only()).await,
    );
    let group = bob.node.peer_group(ROOT).expect("a peer group");
    group.set_members([SecretKey::generate().public()]);
    let path = format!("{ROOT}/{}/cam", mallory.id());
    let _cam = publish_at(&mallory, &path, Audience::Granted).expect("publish");
    let err = step(
        "bob reads mallory's path",
        bob.node.subscribe(path.as_str()).from(mallory.id()),
    )
    .await
    .expect_err("the read claims nothing for a non-member");
    assert!(matches!(err, Error::NotGranted { .. }), "{err:#}");
    for node in [bob, mallory] {
        node.shutdown().await;
    }
}

/// A read of a member's path ignores every other route at that path, such as this node's own.
///
/// The table routes this node's publication, which came first, yet the read
/// resolves over the member's session.
#[tokio::test]
#[traced_test]
async fn a_read_of_a_member_never_resolves_another_route() {
    let (alice, bob) = (open().await, open().await);
    let (groups, path, _cam) = member_cam(&alice, &bob);
    let _local: Publication = alice
        .node
        .publish_at(&path)
        .in_peer_group(&groups[0])
        .build()
        .expect("alice publishes at bob's path");
    routed(&alice.node, path.as_str()).await;
    let read = step("alice reads bob's broadcast", alice.node.subscribe(&path))
        .await
        .expect("subscribe");
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));
    for node in [alice, bob] {
        node.shutdown().await;
    }
}

/// A node in the media relay role is offered no peer group publication on the sessions it dials.
#[tokio::test]
#[traced_test]
async fn a_media_relay_node_is_never_offered_a_peer_group_publication() {
    let relay = TestNode::spawn(with_groups(
        NodeConfig::default()
            .with_media_relay_role()
            .with_policy(Open(Grant::publish_under(prefix("live")))),
    ))
    .await;
    let publisher = open().await;
    let groups = peer_groups(&[&relay, &publisher]);
    let cam: Publication = publisher
        .node
        .publish("cam")
        .in_peer_group(&groups[1])
        .build()
        .expect("publish");
    step(
        "dial in the media relay role",
        relay.node.connect(publisher.id()),
    )
    .await
    .expect("connect");
    eventually("the publisher registers the relay's session", || {
        link_grant(&publisher, relay.id()).is_some()
    })
    .await;
    let session = publisher
        .node
        .sessions()
        .get()
        .into_iter()
        .find(|session| session.peer() == relay.id())
        .expect("the relay's session");
    assert!(session.request().is_media_relay());
    let grant = link_grant(&publisher, relay.id()).expect("a grant");
    assert!(
        !grant.subscribe.matches(cam.path().as_str()),
        "the publisher offers a relay a member's broadcast"
    );
    relay.shutdown().await;
    publisher.shutdown().await;
}

/// Attaches `node` to `relay`, a node that stands in for a media relay.
///
/// A node serves its own publications to whoever dials it, so a publication
/// on `relay` at a member's path is what a media relay would forward there.
fn attach(node: &TestNode, relay: &TestNode) -> MediaRelayLink {
    node.node
        .attach_relay(MediaRelayConfig::iroh(relay.id()))
        .expect("attach")
}

/// Attaches `node` to `relay`, as [`attach`] does, trusted for [`ROOT`].
fn attach_trusted(node: &TestNode, relay: &TestNode) -> MediaRelayLink {
    let config = MediaRelayConfig::iroh(relay.id()).with_trusted_prefix(prefix(ROOT));
    node.node.attach_relay(config).expect("attach")
}

/// A trusted media relay serves a member's path, with the default source and with `Via::Relays`.
#[tokio::test]
#[traced_test]
async fn a_trusted_relay_serves_a_members_path() {
    let (alice, relay) = (open().await, open().await);
    // Bob never runs a node, so only the media relay can serve his path.
    let bob = SecretKey::generate().public();
    let group = alice.node.peer_group(ROOT).expect("a peer group");
    group.set_members([alice.id(), bob]);
    let path = group.path_for(bob, "cam").expect("a path");
    let _cam = publish_at(&relay, path.as_str(), Audience::Granted).expect("publish");
    let link = attach_trusted(&alice, &relay);

    for source in [None, Some(Via::Relays)] {
        let builder = alice.node.subscribe(&path);
        let builder = match source {
            Some(source) => builder.via(source),
            None => builder,
        };
        let read = step("alice reads bob's path through the relay", builder)
            .await
            .expect("subscribe");
        let serving = read.serving_link().expect("a serving link");
        assert_eq!(serving.id, link.id(), "{source:?}");
        assert_eq!(serving.kind, LinkKind::Relay, "{source:?}");
        assert!(read.session().is_none(), "{source:?}");
    }
    for node in [alice, relay] {
        node.shutdown().await;
    }
}

/// With two media relays attached, a read's serving link is the one whose route serves it.
#[tokio::test]
#[traced_test]
async fn the_serving_link_names_one_of_several_relays() {
    let (alice, other, relay) = (open().await, open().await, open().await);
    let path = "shows/cam";
    let _cam = publish_at(&relay, path, Audience::Granted).expect("publish");
    let _other = attach(&alice, &other);
    let link = attach(&alice, &relay);
    let read = step(
        "alice reads the path through the relay",
        alice.node.subscribe(path).via(Via::Relays),
    )
    .await
    .expect("subscribe");
    let serving = read.serving_link().expect("a serving link");
    assert_eq!(serving.id, link.id());
    assert_eq!(serving.kind, LinkKind::Relay);
    for node in [alice, other, relay] {
        node.shutdown().await;
    }
}

/// A route that an untrusted media relay announces at a member's path never serves a read.
///
/// A trusted media relay is attached too, so the read waits on it and only
/// its session may answer.
#[tokio::test]
#[traced_test]
async fn an_untrusted_relay_never_serves_a_members_path() {
    let (alice, untrusted, trusted) = (open().await, open().await, open().await);
    let bob = SecretKey::generate().public();
    let group = alice.node.peer_group(ROOT).expect("a peer group");
    group.set_members([alice.id(), bob]);
    let path = group.path_for(bob, "cam").expect("a path");
    let _forged = publish_at(&untrusted, path.as_str(), Audience::Granted).expect("publish");
    let _untrusted = attach(&alice, &untrusted);
    let _trusted = attach_trusted(&alice, &trusted);
    routed(&alice.node, path.as_str()).await;

    for source in [Via::Any, Via::Relays] {
        let read = tokio::time::timeout(
            Duration::from_secs(3),
            alice.node.subscribe(&path).via(source),
        )
        .await;
        assert!(
            read.is_err(),
            "{source:?}: the untrusted media relay's route served the read"
        );
    }
    for node in [alice, untrusted, trusted] {
        node.shutdown().await;
    }
}

/// A read of a member ends when the member withdraws its broadcast, beside an untrusted relay's route.
///
/// The untrusted media relay's route at the same path stays in the table,
/// and the subscription never yields its broadcast.
#[tokio::test]
#[traced_test]
async fn a_members_broadcasts_end_beside_an_untrusted_relays_route() {
    use n0_future::StreamExt;

    let (alice, bob, untrusted) = (open().await, open().await, open().await);
    let (_groups, path, cam) = member_cam(&alice, &bob);
    let _forged = publish_at(&untrusted, path.as_str(), Audience::Granted).expect("publish");
    let _untrusted = attach(&alice, &untrusted);
    routed(&alice.node, path.as_str()).await;

    let read = step("alice reads bob's broadcast", alice.node.subscribe(&path))
        .await
        .expect("subscribe");
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));
    let mut broadcasts = read.broadcasts();
    step("the broadcast now", broadcasts.next())
        .await
        .expect("a broadcast");

    drop(cam);
    let next = step("the broadcasts end", broadcasts.next()).await;
    assert!(
        next.is_none(),
        "the read moved to the untrusted media relay"
    );
    for node in [alice, bob, untrusted] {
        node.shutdown().await;
    }
}

/// A read of a member moves to a trusted media relay attached later, once the member stops serving it.
#[tokio::test]
#[traced_test]
async fn a_read_moves_to_a_trusted_relay_attached_later() {
    let (alice, bob, relay) = (open().await, open().await, open().await);
    let (_groups, path, cam) = member_cam(&alice, &bob);
    let read = step("alice reads bob's broadcast", alice.node.subscribe(&path))
        .await
        .expect("subscribe");
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));

    let _copy = publish_at(&relay, path.as_str(), Audience::Granted).expect("publish");
    let link = attach_trusted(&alice, &relay);
    let mut status = link.status();
    step("the trusted media relay connects", async {
        while status.get() != MediaRelayStatus::Connected {
            status.updated().await.expect("the link lives");
        }
    })
    .await;
    drop(cam);
    eventually("the read moves to the trusted media relay", || {
        read.serving_link()
            .is_some_and(|serving| serving.id == link.id())
    })
    .await;
    assert!(read.session().is_none());
    for node in [alice, bob, relay] {
        node.shutdown().await;
    }
}

/// Beside a trusted media relay, a member's own broadcast still reads over its session.
#[tokio::test]
#[traced_test]
async fn a_member_reads_directly_beside_a_trusted_relay() {
    let (alice, bob, relay) = (open().await, open().await, open().await);
    let (_groups, path, _cam) = member_cam(&alice, &bob);
    let _link = attach_trusted(&alice, &relay);

    let read = step("alice reads bob's broadcast", alice.node.subscribe(&path))
        .await
        .expect("subscribe");
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));
    for node in [alice, bob, relay] {
        node.shutdown().await;
    }
}

/// A media relay trusted for a peer group's root is offered its publications, any other one is not.
#[tokio::test]
#[traced_test]
async fn only_a_relay_trusted_for_the_root_is_offered_peer_group_publications() {
    let node = open().await;
    let group = node.node.peer_group(ROOT).expect("a peer group");
    group.set_members([SecretKey::generate().public()]);
    let cam: Publication = node
        .node
        .publish("cam")
        .in_peer_group(&group)
        .build()
        .expect("publish");
    let relay = || SecretKey::generate().public();
    let trusted = node
        .node
        .attach_relay(MediaRelayConfig::iroh(relay()).with_trusted_prefix(prefix(ROOT)))
        .expect("attach");
    let untrusted = node
        .node
        .attach_relay(MediaRelayConfig::iroh(relay()))
        .expect("attach");
    let elsewhere = node
        .node
        .attach_relay(MediaRelayConfig::iroh(relay()).with_trusted_prefix(prefix("elsewhere")))
        .expect("attach");
    let offered = |link: &MediaRelayLink| {
        let state = node.node.shared.state.lock().expect("poisoned");
        let entry = state.links.get(&link.id()).expect("a link");
        state
            .link_grant(entry)
            .subscribe
            .matches(cam.path().as_str())
    };
    assert!(
        offered(&trusted),
        "the trusted relay is not offered the publication"
    );
    assert!(
        !offered(&untrusted),
        "an untrusted relay is offered the publication"
    );
    assert!(
        !offered(&elsewhere),
        "a relay trusted for another prefix is offered the publication"
    );
    group.set_members([]);
    assert!(
        !offered(&trusted),
        "the trusted relay is offered the publication of an empty peer group"
    );
    node.shutdown().await;
}

/// A read of a member ends when the member leaves, even if it is added back at once.
#[tokio::test]
#[traced_test]
async fn a_direct_read_ends_though_the_member_is_listed_again_at_once() {
    let (alice, bob) = (open().await, open().await);
    let (groups, path, _cam) = member_cam(&alice, &bob);
    let read = step("alice reads bob's broadcast", alice.node.subscribe(&path))
        .await
        .expect("subscribe");

    groups[0].set_members([alice.id()]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    groups[0].set_members([alice.id(), bob.id()]);
    tokio::time::timeout(Duration::from_millis(500), read.closed())
        .await
        .expect("the read ended at once");
    for node in [alice, bob] {
        node.shutdown().await;
    }
}

/// A read of a member that cannot be reached fails a few seconds later, though a trusted media relay is attached.
#[tokio::test]
#[traced_test]
async fn a_read_of_an_unreachable_member_fails_beside_a_trusted_relay() {
    let (alice, relay) = (open().await, open().await);
    let bob = SecretKey::generate().public();
    let group = alice.node.peer_group(ROOT).expect("a peer group");
    group.set_members([alice.id(), bob]);
    let path = group.path_for(bob, "cam").expect("a path");
    let _link = attach_trusted(&alice, &relay);

    let read = tokio::time::timeout(Duration::from_secs(30), alice.node.subscribe(&path)).await;
    let err = read
        .expect("the read gave up on the relay")
        .expect_err("nothing serves bob's path");
    assert!(!matches!(err, Error::NoRoute { .. }), "{err:#}");
    for node in [alice, relay] {
        node.shutdown().await;
    }
}

/// A read from relays alone never takes a direct peer's route at the path, outside peer group roots too.
#[tokio::test]
#[traced_test]
async fn a_read_from_relays_never_takes_a_direct_route() {
    let (alice, bob, relay) = (open().await, open().await, open().await);
    let cam: Publication = bob.node.publish("cam").build().expect("publish");
    let direct = step(
        "alice reads bob's broadcast directly",
        alice.node.subscribe(cam.path()),
    )
    .await
    .expect("subscribe");
    let link = attach(&alice, &relay);

    let read = tokio::time::timeout(
        Duration::from_secs(3),
        alice.node.subscribe(cam.path()).via(Via::Relays),
    )
    .await;
    assert!(
        read.is_err(),
        "bob's direct route served a read from relays"
    );

    let _copy = publish_at(&relay, cam.path().as_str(), Audience::Granted).expect("publish");
    let read = step(
        "alice reads the relay's copy",
        alice.node.subscribe(cam.path()).via(Via::Relays),
    )
    .await
    .expect("subscribe");
    let serving = read.serving_link().expect("a serving link");
    assert_eq!(serving.id, link.id());
    assert!(read.session().is_none());
    drop(direct);
    for node in [alice, bob, relay] {
        node.shutdown().await;
    }
}

/// A read of a member over a trusted media relay ends at once when the member leaves, and its broadcast closes.
#[tokio::test]
#[traced_test]
async fn a_relay_read_ends_at_once_when_the_member_leaves() {
    let (alice, relay) = (open().await, open().await);
    let bob = SecretKey::generate().public();
    let group = alice.node.peer_group(ROOT).expect("a peer group");
    group.set_members([alice.id(), bob]);
    let path = group.path_for(bob, "cam").expect("a path");
    let _cam = publish_at(&relay, path.as_str(), Audience::Granted).expect("publish");
    let link = attach_trusted(&alice, &relay);
    let read = step(
        "alice reads bob's path through the relay",
        alice.node.subscribe(&path),
    )
    .await
    .expect("subscribe");
    assert_eq!(
        read.serving_link().map(|serving| serving.id),
        Some(link.id())
    );

    group.set_members([alice.id()]);
    tokio::time::timeout(Duration::from_millis(500), read.closed())
        .await
        .expect("the read ended at once");
    assert!(
        read.broadcast().is_closed(),
        "the read still hands out the relay's broadcast"
    );
    for node in [alice, relay] {
        node.shutdown().await;
    }
}

/// A read of a member ends at once when its peer group goes, and never moves to an untrusted media relay's route.
#[tokio::test]
#[traced_test]
async fn a_read_ends_when_its_peer_group_goes() {
    let (alice, bob, untrusted) = (open().await, open().await, open().await);
    let (mut groups, path, _cam) = member_cam(&alice, &bob);
    let _forged = publish_at(&untrusted, path.as_str(), Audience::Granted).expect("publish");
    let _untrusted = attach(&alice, &untrusted);
    let read = step("alice reads bob's broadcast", alice.node.subscribe(&path))
        .await
        .expect("subscribe");
    assert_eq!(read.session().map(|session| session.peer()), Some(bob.id()));

    drop(groups.remove(0));
    tokio::time::timeout(Duration::from_millis(500), read.closed())
        .await
        .expect("the read ended at once");
    assert!(read.broadcast().is_closed());
    assert!(
        read.serving_link()
            .is_none_or(|serving| serving.kind != LinkKind::Relay)
    );
    for node in [alice, bob, untrusted] {
        node.shutdown().await;
    }
}
