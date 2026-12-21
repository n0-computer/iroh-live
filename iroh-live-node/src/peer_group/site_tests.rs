//! Tests of site forwarding on nodes in one process.
//!
//! [`Lab`] names sites and admits members, independent of the machine's addresses.

use iroh::EndpointId;
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

use super::{LinkView, PeerGroup, PeerGroupOptions, SiteContext, SiteId, SiteRule, SiteView};
use crate::{
    Error, Grant, NodeConfig,
    policy::Open,
    test_util::{TestNode, eventually, step, with_groups},
};

/// The root of the test peer group, in the group's peer area that [`with_groups`] declares.
const ROOT: &str = "groups/party";

/// A site rule that names the site, and admits a member while this node holds a connection with it.
#[derive(Debug, Clone)]
struct Lab {
    site: &'static str,
    /// Whether the rule admits anyone at all.
    admits: bool,
    /// Whether the node may be its site's ingress.
    ingress: bool,
}

impl Lab {
    /// Returns the rule of a node at site `site`.
    fn at(site: &'static str) -> Self {
        Self {
            site,
            admits: true,
            ingress: true,
        }
    }
}

impl SiteRule for Lab {
    fn local_site(&self, ctx: &SiteContext<'_>) -> Option<SiteId> {
        Some(SiteId::named(ctx.root(), self.site))
    }

    fn shares_site(&self, _peer: EndpointId, link: &LinkView<'_>, _ctx: &SiteContext<'_>) -> bool {
        self.admits && link.selected().is_some()
    }
}

/// Spawns a node that declares `groups/{group}/{peer}`, whose policy lets every peer read everything and publish at its spot in `live`.
async fn open_node() -> TestNode {
    let live: moq_net::Prefix = "live".parse().expect("a prefix");
    TestNode::spawn(with_groups(
        NodeConfig::default().with_policy(Open(Grant::publish_under(live))),
    ))
    .await
}

/// Creates the peer group at [`ROOT`] on each node with its rule, all of them members, and exchanges their hints.
fn site_groups(nodes: &[(&TestNode, Option<Lab>)]) -> Vec<PeerGroup> {
    let members: Vec<EndpointId> = nodes.iter().map(|(node, _)| node.id()).collect();
    let groups: Vec<PeerGroup> = nodes
        .iter()
        .map(|(node, rule)| {
            let options = match rule {
                Some(rule) => PeerGroupOptions::default()
                    .with_site_forwarding(true)
                    .with_site_rule(rule.clone())
                    .with_ingress(rule.ingress),
                None => PeerGroupOptions::default(),
            };
            let group = node
                .node
                .peer_group_with(ROOT, options)
                .expect("a peer group");
            group.set_members(members.iter().copied());
            group
        })
        .collect();
    exchange_hints(&groups, &members);
    groups
}

/// Hands every member's hint to every other member.
fn exchange_hints(groups: &[PeerGroup], members: &[EndpointId]) {
    for (from, group) in members.iter().zip(groups) {
        let hint = group.local_hint().get();
        for (to, other) in members.iter().zip(groups) {
            if to != from {
                other.apply_hint(*from, &hint).expect("a valid hint");
            }
        }
    }
}

/// Returns the site view of `group` now.
fn view(group: &PeerGroup) -> SiteView {
    group.site().get()
}

/// The plan names one ingress per remote member, and the site rule decides whom it admits.
#[tokio::test]
#[traced_test]
async fn the_site_view_follows_the_hints_and_the_rule() {
    let (alice, bob, carol) = (open_node().await, open_node().await, open_node().await);
    let groups = site_groups(&[
        (&alice, Some(Lab::at("lab"))),
        (&bob, Some(Lab::at("lab"))),
        (&carol, Some(Lab::at("home"))),
    ]);
    step("bob connects to alice", bob.node.connect(alice.id()))
        .await
        .expect("connect");
    eventually("alice and bob admit each other", || {
        view(&groups[0]).members.contains(&bob.id())
            && view(&groups[1]).members.contains(&alice.id())
    })
    .await;
    let (at_alice, at_bob) = (view(&groups[0]), view(&groups[1]));
    assert_eq!(at_alice.site, at_bob.site);
    assert_ne!(at_alice.site, view(&groups[2]).site);
    let ingress: Vec<_> = [&at_alice, &at_bob]
        .iter()
        .flat_map(|view| view.ingress_for.iter().copied())
        .collect();
    assert_eq!(ingress, vec![carol.id()], "one ingress for carol");
    assert!(
        view(&groups[2]).members.is_empty(),
        "carol is alone at home"
    );
    assert!(view(&groups[2]).ingress_for.is_empty());
    for node in [alice, bob, carol] {
        node.shutdown().await;
    }
}

/// A rule that admits nobody keeps the plan, and admits no member.
#[tokio::test]
#[traced_test]
async fn a_rule_that_admits_nobody_admits_no_member() {
    let (alice, bob) = (open_node().await, open_node().await);
    let closed = Lab {
        admits: false,
        ..Lab::at("lab")
    };
    let groups = site_groups(&[(&alice, Some(closed)), (&bob, Some(Lab::at("lab")))]);
    step("bob connects to alice", bob.node.connect(alice.id()))
        .await
        .expect("connect");
    eventually("bob admits alice", || {
        view(&groups[1]).members.contains(&alice.id())
    })
    .await;
    assert!(view(&groups[0]).members.is_empty());
    for node in [alice, bob] {
        node.shutdown().await;
    }
}

/// A member that refuses to be an ingress takes part in its site, and the others pull every remote member.
#[tokio::test]
#[traced_test]
async fn a_member_without_ingress_reads_through_the_others() {
    let (alice, bob) = (open_node().await, open_node().await);
    let (carol, dave) = (open_node().await, open_node().await);
    let no_ingress = Lab {
        ingress: false,
        ..Lab::at("lab")
    };
    let groups = site_groups(&[
        (&alice, Some(no_ingress)),
        (&bob, Some(Lab::at("lab"))),
        (&carol, Some(Lab::at("home"))),
        (&dave, Some(Lab::at("office"))),
    ]);
    let hint = super::hint::Hint::decode(&groups[0].local_hint().get()).expect("a hint");
    assert!(!hint.willing, "alice's hint refuses the ingress");
    step("bob connects to alice", bob.node.connect(alice.id()))
        .await
        .expect("connect");
    eventually("alice and bob admit each other", || {
        view(&groups[0]).members.contains(&bob.id())
            && view(&groups[1]).members.contains(&alice.id())
    })
    .await;
    assert!(
        view(&groups[0]).ingress_for.is_empty(),
        "alice pulls nobody"
    );
    assert_eq!(
        view(&groups[1]).ingress_for,
        [carol.id(), dave.id()].into_iter().collect(),
        "bob pulls every remote member"
    );
    for node in [alice, bob, carol, dave] {
        node.shutdown().await;
    }
}

/// Hints from outside the member list, broken, old and far ahead ones are refused, and an empty one drops the member's.
#[tokio::test]
#[traced_test]
async fn a_hint_from_a_non_member_or_an_old_one_is_refused() {
    let (alice, bob) = (open_node().await, open_node().await);
    let groups = site_groups(&[(&alice, Some(Lab::at("lab"))), (&bob, Some(Lab::at("lab")))]);
    let outsider = iroh::SecretKey::generate().public();
    let hint = groups[1].local_hint().get();
    let err = groups[0]
        .apply_hint(outsider, &hint)
        .expect_err("not a member");
    assert!(
        matches!(
            err,
            Error::InvalidHint {
                source: super::HintError::NotMember,
                ..
            }
        ),
        "{err:#}"
    );
    groups[0]
        .apply_hint(bob.id(), &hint)
        .expect("the same hint again");
    let mut old = hint.clone();
    old[2..10].copy_from_slice(&0u64.to_le_bytes());
    let err = groups[0]
        .apply_hint(bob.id(), &old)
        .expect_err("an older hint");
    assert!(
        matches!(
            err,
            Error::InvalidHint {
                source: super::HintError::Stale,
                ..
            }
        ),
        "{err:#}"
    );
    let mut ahead = hint.clone();
    ahead[2..10].copy_from_slice(&u64::MAX.to_le_bytes());
    let err = groups[0]
        .apply_hint(bob.id(), &ahead)
        .expect_err("a hint dated far ahead");
    assert!(
        matches!(
            err,
            Error::InvalidHint {
                source: super::HintError::Ahead,
                ..
            }
        ),
        "{err:#}"
    );
    let err = groups[0]
        .apply_hint(bob.id(), &[9])
        .expect_err("an unknown version");
    assert!(matches!(err, Error::InvalidHint { .. }), "{err:#}");
    let err = groups[0]
        .apply_hint(bob.id(), &hint)
        .expect_err("a refused hint keeps the last sequence number");
    assert!(
        matches!(
            err,
            Error::InvalidHint {
                source: super::HintError::Stale,
                ..
            }
        ),
        "{err:#}"
    );
    groups[0]
        .apply_hint(bob.id(), &[])
        .expect("an empty hint drops bob's");
    groups[0]
        .apply_hint(bob.id(), &old)
        .expect("any hint after the drop");
    for node in [alice, bob] {
        node.shutdown().await;
    }
}

/// A newer hint this node cannot use takes the last one out of the plan, so a consent the member may have taken back no longer counts.
#[tokio::test]
#[traced_test]
async fn an_unusable_hint_replaces_the_last_one() {
    let (alice, bob, carol) = (open_node().await, open_node().await, open_node().await);
    let groups = site_groups(&[
        (&alice, Some(Lab::at("lab"))),
        (&bob, Some(Lab::at("lab"))),
        (&carol, Some(Lab::at("home"))),
    ]);
    step("bob connects to alice", bob.node.connect(alice.id()))
        .await
        .expect("connect");
    let lab_pulls_carol = || {
        groups[..2]
            .iter()
            .any(|group| view(group).ingress_for.contains(&carol.id()))
    };
    eventually("the lab pulls carol", lab_pulls_carol).await;
    let mut newer = groups[2].local_hint().get();
    newer[0] = 2;
    for group in &groups[..2] {
        let err = group
            .apply_hint(carol.id(), &newer)
            .expect_err("an unknown version");
        assert!(
            matches!(
                err,
                Error::InvalidHint {
                    source: super::HintError::Version(2),
                    ..
                }
            ),
            "{err:#}"
        );
    }
    eventually("nobody pulls carol", || !lab_pulls_carol()).await;
    for node in [alice, bob, carol] {
        node.shutdown().await;
    }
}

/// A node in the media relay role cannot forward for its site.
#[tokio::test]
#[traced_test]
async fn a_media_relay_role_node_refuses_site_forwarding() {
    let media_relay =
        TestNode::spawn(with_groups(NodeConfig::default().with_media_relay_role())).await;
    let err = media_relay
        .node
        .peer_group_with(ROOT, PeerGroupOptions::default().with_site_forwarding(true))
        .expect_err("a node in the media relay role");
    assert!(
        matches!(err, Error::MediaRelayRoleSiteForwarding { .. }),
        "{err:#}"
    );
    media_relay
        .node
        .peer_group(ROOT)
        .expect("a peer group without site forwarding");
    media_relay.shutdown().await;
}
