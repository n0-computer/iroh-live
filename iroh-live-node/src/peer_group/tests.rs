//! Tests of groups on nodes in one process.
//!
//! Localhost has no public address, so each node gets one through the site
//! hook: sites L and M stand for two NATed networks.

use std::{collections::BTreeSet, net::Ipv4Addr, time::Duration};

use iroh::EndpointId;
use moq_net::{Path, broadcast};
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

use super::{
    PeerGroup, PeerGroupId, PeerGroupOptions, peer_group_id, peer_group_id_with, site::test_hook,
};
use crate::{
    Audience, ConnectOptions, Error, Grant, NodeConfig, Publication, Reach, Session, Subscription,
    policy::Open,
    publish::AudienceKind,
    state::SessionKind,
    test_util::{TestNode, eventually, step},
};

/// The root of the test group.
const ROOT: &str = "party";

/// How long a test waits to be sure something does not arrive.
const QUIET: Duration = Duration::from_secs(2);

/// One member: its node, its group handle and its publication.
struct Member {
    node: TestNode,
    group: PeerGroup,
    _publication: Publication,
}

impl Member {
    /// Returns the path the member publishes at.
    fn path(&self) -> Path {
        cam(self.node.id())
    }
}

/// Returns the path member `id` publishes at.
fn cam(id: EndpointId) -> Path {
    Path::new(&format!("{ROOT}/{id}/cam")).expect("a valid path")
}

/// Publishes at exactly `path` for `audience`.
fn publish_at(node: &TestNode, path: &str, audience: Audience) -> Result<Publication, Error> {
    node.node.publish_at(path).audience(audience).build()
}

/// Spawns a node that lets every peer do everything.
async fn open_node() -> TestNode {
    TestNode::spawn(NodeConfig::default().with_policy(Open(Grant::everything()))).await
}

/// Spawns members, one per entry of `sites`, each at that public address.
///
/// `None` is a member whose group does not forward, as an old node behaves:
/// it publishes no hint. Every member lists all of them.
async fn members(sites: &[Option<Ipv4Addr>], forwarding: bool) -> Vec<Member> {
    let mut nodes = Vec::new();
    for site in sites {
        let node = open_node().await;
        if let Some(addr) = site {
            test_hook::set_public_v4(node.id(), *addr);
        }
        nodes.push((node, site.is_some() && forwarding));
    }
    let ids: Vec<EndpointId> = nodes.iter().map(|(node, _)| node.id()).collect();
    let mut members = Vec::new();
    for (node, forwarding) in nodes {
        let options = PeerGroupOptions::default().with_forwarding(forwarding);
        let group = node.node.peer_group(ROOT, options).expect("a group");
        group.set_members(ids.iter().copied());
        let publication = node
            .node
            .publish("cam")
            .to_peer_group(&group)
            .build()
            .expect("publish");
        members.push(Member {
            node,
            group,
            _publication: publication,
        });
    }
    members
}

/// Waits until each member's plan lists `site` of the others in its site.
async fn settled(members: &[Member], sites: &[&[usize]]) {
    eventually("the plans list every site", || {
        sites.iter().all(|site| {
            site.iter().all(|&n| {
                let expected: BTreeSet<EndpointId> = site
                    .iter()
                    .filter(|&&other| other != n)
                    .map(|&other| members[other].node.id())
                    .collect();
                members[n].group.forwarding_plan().get().site_members == expected
            })
        })
    })
    .await;
}

/// Returns the member of `site` whose plan names it the ingress for `path`.
async fn ingress_of(members: &[Member], site: &[usize], path: &Path) -> usize {
    let mut found = None;
    eventually(&format!("one ingress for {path}"), || {
        let ingress: Vec<usize> = site
            .iter()
            .copied()
            .filter(|&n| {
                members[n]
                    .group
                    .forwarding_plan()
                    .get()
                    .ingress_paths
                    .contains(path)
            })
            .collect();
        found = ingress.first().copied();
        ingress.len() == 1
    })
    .await;
    found.expect("an ingress")
}

/// Returns the kinds of `node`'s sessions with `peer`.
fn kinds(sessions: &[Session], peer: EndpointId) -> Vec<SessionKind> {
    sessions
        .iter()
        .filter(|session| session.peer() == peer)
        .map(|session| session.inner.kind)
        .collect()
}

/// Reports whether `subscription` reads through a route its node's own forwarder session landed.
fn reads_own_forwarder(subscription: &Subscription) -> bool {
    subscription.session().is_none() && subscription.serving_link().is_none()
}

/// Shuts every member down.
async fn shutdown(members: &[Member]) {
    for member in members {
        member.node.shutdown().await;
    }
}

#[test]
fn the_same_root_gives_the_same_group_id() {
    let root = Path::new("party").expect("a path");
    assert_eq!(peer_group_id(&root), peer_group_id(&root));
    assert_ne!(
        peer_group_id(&root),
        peer_group_id(&Path::new("party2").expect("a path"))
    );
    assert_ne!(
        peer_group_id_with(&root, &[1; 32]),
        peer_group_id_with(&root, &[2; 32]),
        "two authorities on one root"
    );
    assert_eq!(peer_group_id(&root), peer_group_id_with(&root, &[0; 32]));
}

#[tokio::test]
#[traced_test]
async fn overlapping_roots_and_foreign_audiences_are_refused() {
    let node = open_node().await;
    let group = node
        .node
        .peer_group("party", PeerGroupOptions::default())
        .expect("a group");
    let again = node
        .node
        .peer_group("party", PeerGroupOptions::default())
        .expect("the same group");
    assert_eq!(again.id(), group.id());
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
    let err = publish_at(&node, "party/.hint/me", group.audience()).expect_err("the hint subtree");
    assert!(matches!(err, Error::ReservedPath { .. }), "{err:#}");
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

#[tokio::test]
#[traced_test]
async fn a_second_call_returns_the_peer_group_with_the_same_options_only() {
    let node = open_node().await;
    let root = Path::new(ROOT).expect("a path");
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
        .peer_group(ROOT, PeerGroupOptions::default().with_forwarding(true))
        .expect_err("other options");
    assert!(matches!(err, Error::PeerGroupExists { .. }), "{err:#}");
    assert_eq!(
        node.node.peer_group_at(&root).map(|group| group.id()),
        Some(group.id())
    );
    drop((group, again));
    assert!(
        node.node.peer_group_at(&root).is_none(),
        "after the last drop"
    );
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
        kinds(&b.node.sessions().get(), a.id()) == [SessionKind::ForwarderAccepted]
    })
    .await;
    let plain = step("dial plainly", a.node.connect(b.id()))
        .await
        .expect("connect");
    assert_eq!(plain.inner.kind, SessionKind::Plain, "a separate session");
    a.shutdown().await;
    b.shutdown().await;
}

/// Two sites, L = {A, B, C} and M = {D, E}, plus O on L, which publishes no hint.
#[tokio::test]
#[traced_test]
async fn each_site_reads_a_remote_broadcast_through_its_ingress() {
    let l = Some(Ipv4Addr::new(198, 18, 1, 1));
    let m = Some(Ipv4Addr::new(198, 18, 2, 1));
    let members = members(&[l, l, l, m, m, None], true).await;
    let (site_l, site_m): (&[usize], &[usize]) = (&[0, 1, 2], &[3, 4]);
    let old = 5;
    step("plans settle", settled(&members, &[site_l, site_m])).await;

    for (viewers, publishers) in [(site_l, site_m), (site_m, site_l)] {
        for &publisher in publishers {
            let path = members[publisher].path();
            let ingress = ingress_of(&members, viewers, &path).await;
            for &viewer in viewers {
                let subscription = step(
                    "subscribe",
                    members[viewer]
                        .node
                        .node
                        .subscribe(path.clone(), Reach::Direct(members[publisher].node.id())),
                )
                .await
                .expect("subscribe");
                let want = members[ingress].node.id();
                let what = format!("viewer {viewer} reads {path} through ingress {ingress}");
                eventually(&what, || match viewer == ingress {
                    true => reads_own_forwarder(&subscription),
                    false => subscription.session().is_some_and(|s| s.peer() == want),
                })
                .await;
            }
        }
    }

    // The member without a hint reads and is read directly, without forwarder sessions.
    let o = members[old].node.id();
    for &other in site_l.iter().chain(site_m) {
        let subscription = step(
            "subscribe from the old node",
            members[old].node.node.subscribe(
                members[other].path(),
                Reach::Direct(members[other].node.id()),
            ),
        )
        .await
        .expect("subscribe");
        let peer = members[other].node.id();
        eventually("the old node reads directly", || {
            subscription.session().is_some_and(|s| s.peer() == peer)
        })
        .await;
        let subscription = step(
            "subscribe to the old node",
            members[other]
                .node
                .node
                .subscribe(members[old].path(), Reach::Direct(o)),
        )
        .await
        .expect("subscribe");
        eventually("the old node is read directly", || {
            subscription.session().is_some_and(|s| s.peer() == o)
        })
        .await;
        let sessions = members[other].node.node.sessions().get();
        assert!(
            kinds(&sessions, o)
                .iter()
                .all(|kind| *kind == SessionKind::Plain),
            "a forwarder session with the old node"
        );
    }
    shutdown(&members).await;
}

#[tokio::test]
#[traced_test]
async fn a_forwarder_serves_neither_outsiders_nor_peers_publications() {
    let l = Some(Ipv4Addr::new(198, 18, 3, 1));
    let m = Some(Ipv4Addr::new(198, 18, 4, 1));
    let members = members(&[l, l, m], true).await;
    step("plans settle", settled(&members, &[&[0, 1], &[2]])).await;
    let remote = &members[2];
    let path = remote.path();
    let ingress = ingress_of(&members, &[0, 1], &path).await;
    let viewer = 1 - ingress;

    // A `Peers` publication of the remote member, for the ingress alone.
    let secret = "private/secret";
    let _secret = remote
        .node
        .node
        .publish_at(secret)
        .to_peers([members[ingress].node.id()])
        .build::<broadcast::Producer>()
        .expect("publish");
    step(
        "the ingress reads the secret directly",
        members[ingress]
            .node
            .node
            .subscribe(secret, Reach::Direct(remote.node.id())),
    )
    .await
    .expect("subscribe");
    let reached = tokio::time::timeout(
        QUIET,
        members[viewer]
            .node
            .node
            .subscribe(secret, Reach::Direct(members[ingress].node.id())),
    )
    .await;
    assert!(
        !matches!(reached, Ok(Ok(_))),
        "the secret reached a third node"
    );

    // A node outside the group, on the ingress's network, gets nothing forwarded.
    let outsider = open_node().await;
    let session = step(
        "the outsider connects to the ingress",
        outsider.node.connect(members[ingress].node.id()),
    )
    .await
    .expect("connect");
    let reached = tokio::time::timeout(QUIET, session.subscribe(path.clone())).await;
    assert!(
        !matches!(reached, Ok(Ok(_))),
        "the outsider read a forwarded path"
    );
    outsider.shutdown().await;
    shutdown(&members).await;
}

#[tokio::test]
#[traced_test]
async fn a_member_whose_peer_group_ends_leaves_the_site_at_once() {
    let l = Some(Ipv4Addr::new(198, 18, 8, 1));
    let m = Some(Ipv4Addr::new(198, 18, 9, 1));
    let mut members = members(&[l, l, m], true).await;
    step("plans settle", settled(&members, &[&[0, 1], &[2]])).await;
    let Member {
        node: gone,
        group,
        _publication,
    } = members.remove(1);
    drop(group);
    // Well inside the two minutes a hint stays valid.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !members[0]
            .group
            .forwarding_plan()
            .get()
            .site_members
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the remaining member still plans with the gone one");
    gone.shutdown().await;
    shutdown(&members).await;
}

#[tokio::test]
#[traced_test]
async fn without_forwarding_no_node_holds_a_forwarder_session() {
    let l = Some(Ipv4Addr::new(198, 18, 5, 1));
    let m = Some(Ipv4Addr::new(198, 18, 6, 1));
    let members = members(&[l, l, m], false).await;
    for viewer in 0..members.len() {
        for publisher in (0..members.len()).filter(|&n| n != viewer) {
            let peer = members[publisher].node.id();
            let subscription = step(
                "subscribe",
                members[viewer]
                    .node
                    .node
                    .subscribe(members[publisher].path(), Reach::Direct(peer)),
            )
            .await
            .expect("subscribe");
            assert_eq!(
                subscription.session().map(|session| session.peer()),
                Some(peer)
            );
        }
    }
    for member in &members {
        assert!(
            member
                .node
                .node
                .sessions()
                .get()
                .iter()
                .all(|session| session.inner.kind == SessionKind::Plain)
        );
        assert_eq!(
            member.group.forwarding_plan().get(),
            super::ForwardingPlan::default(),
            "no plan without forwarding"
        );
    }
    shutdown(&members).await;
}

/// Two members at one site whose nodes admit only a chain from a principal.
///
/// With `tokens`, each member's peer group presents its chain.
#[cfg(feature = "rcan")]
async fn verifying_members(tokens: bool) -> Vec<(TestNode, PeerGroup)> {
    use crate::{
        Direction,
        policy::{Chain, MoqCapability, RcanVerifier, Rejection, Verify, from_fn},
    };

    let principal = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
    let root: moq_net::Prefix = ROOT.parse().expect("a prefix");
    let site = Ipv4Addr::new(198, 18, 7, 1);
    let mut nodes = Vec::new();
    for _ in 0..2 {
        let verifier = RcanVerifier::new(principal.verifying_key()).with_root(root.clone());
        // A dialed peer presents no token, so the node admits its own dials.
        let dialed = from_fn(
            |request: &crate::policy::PeerRequest| match request.direction() {
                Direction::Dialed => Ok(Grant::nothing().into()),
                _ => Err(Rejection::new("no valid chain")),
            },
        );
        let config = NodeConfig::default().with_policy(Verify::new(verifier).with_fallback(dialed));
        let node = TestNode::spawn(config).await;
        test_hook::set_public_v4(node.id(), site);
        nodes.push(node);
    }
    let ids: Vec<EndpointId> = nodes.iter().map(TestNode::id).collect();
    let capability = MoqCapability::new()
        .with_publish(root.clone())
        .with_subscribe(root.clone());
    let expires = std::time::SystemTime::now() + Duration::from_secs(3600);
    let mut members = Vec::new();
    for node in nodes {
        let mut options = PeerGroupOptions::default().with_forwarding(true);
        if tokens {
            let chain = Chain::issue(
                &principal,
                node.id().as_verifying_key(),
                &capability,
                expires,
            );
            options = options.with_token(chain);
        }
        let group = node.node.peer_group(ROOT, options).expect("a peer group");
        group.set_members(ids.iter().copied());
        members.push((node, group));
    }
    members
}

#[cfg(feature = "rcan")]
#[tokio::test]
#[traced_test]
async fn members_that_verify_tokens_read_each_other_with_the_group_token() {
    let members = verifying_members(true).await;
    eventually("each member lists the other in its site", || {
        members
            .iter()
            .all(|(_, group)| group.forwarding_plan().get().site_members.len() == 1)
    })
    .await;
    for (node, _) in &members {
        node.shutdown().await;
    }
}

#[cfg(feature = "rcan")]
#[tokio::test]
#[traced_test]
async fn without_the_token_members_that_verify_stay_apart_and_warn_once() {
    let members = verifying_members(false).await;
    tokio::time::sleep(QUIET).await;
    for (_, group) in &members {
        assert!(group.forwarding_plan().get().site_members.is_empty());
    }
    logs_assert(|lines: &[&str]| {
        let warnings = lines
            .iter()
            .filter(|line| line.contains("refused the peer group's"))
            .count();
        match warnings {
            1..=2 => Ok(()),
            n => Err(format!("{n} warnings, one per member expected")),
        }
    });
    for (node, _) in &members {
        node.shutdown().await;
    }
}

/// Returns a sealed hint for `group`, signed by `key` at `site`, issued at `issued_ms`.
fn sealed_hint(
    key: &iroh::SecretKey,
    group: PeerGroupId,
    site: Option<super::SiteId>,
    issued_ms: u64,
) -> Vec<u8> {
    let signed = super::Hint::new(group, site, issued_ms).sign(key);
    super::hint::seal(&key.public(), &signed)
}

/// Reports whether `err` is an [`Error::InvalidHint`] for `want`.
fn refused_for(err: &Error, want: super::HintError) -> bool {
    matches!(err, Error::InvalidHint { reason, .. } if *reason == want)
}

/// `apply_hint` checks a hint as the hint tracks do, and also its signer and its age.
#[tokio::test]
#[traced_test]
async fn apply_hint_refuses_forged_foreign_stale_and_outside_hints() {
    let node = open_node().await;
    let options = PeerGroupOptions::default()
        .with_forwarding(true)
        .with_app_hints();
    let group = node.node.peer_group(ROOT, options).expect("a group");
    let member = iroh::SecretKey::generate();
    let outsider = iroh::SecretKey::generate();
    group.set_members([member.public()]);
    let site = Some(super::SiteId::new(group.id(), Ipv4Addr::new(198, 18, 1, 1)));
    let now = super::now_ms();

    let hint = sealed_hint(&member, group.id(), site, now);
    assert_eq!(
        group.apply_hint(&hint).expect("a valid hint"),
        member.public()
    );

    // A changed site breaks the signature.
    let mut forged = sealed_hint(&member, group.id(), site, now + 1);
    let site_byte = 32 + 1 + 32 + 1;
    forged[site_byte] ^= 1;
    let err = group.apply_hint(&forged).expect_err("a changed site");
    assert!(refused_for(&err, super::HintError::Signature), "{err:#}");

    let other = PeerGroupId::from_bytes([9; 32]);
    let err = group
        .apply_hint(&sealed_hint(&member, other, site, now + 2))
        .expect_err("another peer group");
    assert!(refused_for(&err, super::HintError::PeerGroup), "{err:#}");

    let err = group
        .apply_hint(&sealed_hint(&member, group.id(), site, now - 1))
        .expect_err("an older hint");
    assert!(refused_for(&err, super::HintError::Stale), "{err:#}");
    let err = group.apply_hint(&hint).expect_err("the same hint again");
    assert!(refused_for(&err, super::HintError::Stale), "{err:#}");

    let err = group
        .apply_hint(&sealed_hint(&outsider, group.id(), site, now))
        .expect_err("a signer outside the list");
    assert!(refused_for(&err, super::HintError::NotMember), "{err:#}");
    let err = group.apply_hint(&[1, 2, 3]).expect_err("too short");
    assert!(refused_for(&err, super::HintError::Malformed), "{err:#}");
    node.shutdown().await;
}

/// With app hints, the hints travel through the application and no hint track is published.
#[tokio::test]
#[traced_test]
async fn app_hints_settle_the_plan_without_hint_tracks() {
    let l = Ipv4Addr::new(198, 18, 1, 1);
    let m = Ipv4Addr::new(198, 18, 2, 1);
    let mut nodes = Vec::new();
    for addr in [l, l, m] {
        let node = open_node().await;
        test_hook::set_public_v4(node.id(), addr);
        nodes.push(node);
    }
    let ids: Vec<EndpointId> = nodes.iter().map(TestNode::id).collect();
    let mut members = Vec::new();
    for node in nodes {
        let options = PeerGroupOptions::default()
            .with_forwarding(true)
            .with_app_hints();
        let group = node.node.peer_group(ROOT, options).expect("a group");
        group.set_members(ids.iter().copied());
        let publication = node
            .node
            .publish("cam")
            .to_peer_group(&group)
            .build()
            .expect("publish");
        members.push(Member {
            node,
            group,
            _publication: publication,
        });
    }
    // The application's channel: each member's hint goes to every other member.
    let groups: Vec<PeerGroup> = members.iter().map(|member| member.group.clone()).collect();
    let mut carriers = Vec::new();
    for (n, member) in members.iter().enumerate() {
        let mut local = member.group.local_hint();
        let others: Vec<PeerGroup> = groups
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != n)
            .map(|(_, group)| group.clone())
            .collect();
        carriers.push(n0_future::task::AbortOnDropHandle::new(tokio::spawn(
            async move {
                loop {
                    let hint = local.get();
                    if !hint.is_empty() {
                        for group in &others {
                            group.apply_hint(&hint).ok();
                        }
                    }
                    if local.updated().await.is_err() {
                        return;
                    }
                }
            },
        )));
    }
    step("plans settle", settled(&members, &[&[0, 1], &[2]])).await;
    for member in &members {
        let hint_tracks = member
            .node
            .node
            .publications()
            .get()
            .iter()
            .filter(|path| super::is_hint_path(&Path::new(ROOT).expect("a root"), path))
            .count();
        assert_eq!(hint_tracks, 0, "a hint track with app hints");
    }
    shutdown(&members).await;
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
