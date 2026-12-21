//! Site forwarding: members at one site read remote members through one of them.
//!
//! [`Lab`] names sites and admits members, independent of the machine's addresses.

mod common;

use std::{
    collections::BTreeSet,
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use common::{
    MAX_AGE, TestNode, eventually, publish_from, read_counter, reading, session_with, step,
    subscription,
};
use iroh::EndpointId;
use iroh_live_node::{
    Audience, Grant, NodeConfig, PeerGroup, Publication, Subscription, Via,
    policy::{self, Open, PeerRequest, Rejection},
    site::{LinkView, PeerGroupOptions, SiteContext, SiteId, SiteRule, SiteView},
    test_util::with_groups,
};
use moq_net::track;
use n0_future::{FuturesUnordered, StreamExt, task::AbortOnDropHandle};
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

/// The root of the test peer group, in the group's peer area that [`with_groups`] declares.
const ROOT: &str = "groups/party";

/// Where each member counts from, so a read shows whose broadcast it got.
const COUNT_STEP: u64 = 1_000_000_000;

/// A site rule that names the site, and admits the peers it lists while this node holds a connection with them.
#[derive(Debug, Clone)]
struct Lab {
    site: &'static str,
    /// The peers the rule admits at all, or `None` for every one.
    trusted: Option<BTreeSet<EndpointId>>,
    /// Whether the node may be its site's ingress.
    ingress: bool,
    /// Whether the members at other sites may read the node through their ingress.
    forwarded: bool,
    /// Set to make the rule panic on its next call.
    panics: Arc<AtomicBool>,
}

impl Lab {
    /// Returns the rule of a node at site `site`.
    fn at(site: &'static str) -> Self {
        Self {
            site,
            trusted: None,
            ingress: true,
            forwarded: true,
            panics: Arc::default(),
        }
    }
}

impl SiteRule for Lab {
    fn local_site(&self, ctx: &SiteContext<'_>) -> Option<SiteId> {
        assert!(!self.panics.load(Ordering::Relaxed), "the site rule failed");
        Some(SiteId::named(ctx.root(), self.site))
    }

    fn shares_site(&self, peer: EndpointId, link: &LinkView<'_>, _ctx: &SiteContext<'_>) -> bool {
        assert!(!self.panics.load(Ordering::Relaxed), "the site rule failed");
        self.trusted
            .as_ref()
            .is_none_or(|trusted| trusted.contains(&peer))
            && link.selected().is_some()
    }
}

/// A member: its node and its handle on the peer group.
struct Member {
    node: TestNode,
    group: PeerGroup,
}

impl Member {
    fn id(&self) -> EndpointId {
        self.node.id()
    }

    /// Returns the path of `member`'s camera.
    fn cam_of(&self, member: EndpointId) -> moq_net::Path {
        self.group.path_for(member, "cam").expect("a path")
    }

    /// Returns the members this member pulls for its site.
    fn pulls(&self) -> BTreeSet<EndpointId> {
        self.group.site().get().ingress_for
    }
}

/// Returns a grant that lets a peer read everything and publish at its spot in `live`.
fn live() -> Grant {
    Grant::publish_under("live".parse::<moq_net::Prefix>().expect("a prefix"))
}

/// Returns the config of a node that declares `groups/{group}/{peer}`, whose policy grants every peer [`live`].
fn open() -> NodeConfig {
    with_groups(NodeConfig::default().with_policy(Open(live())))
}

/// Spawns one member per rule, a member without site forwarding for `None`, and exchanges their hints.
async fn members(rules: Vec<Option<Lab>>) -> Vec<Member> {
    let configs = rules.iter().map(|_| open()).collect();
    members_with(rules, configs).await
}

/// Spawns one member per rule with its node config, as [`members`] does.
async fn members_with(rules: Vec<Option<Lab>>, configs: Vec<NodeConfig>) -> Vec<Member> {
    let mut nodes = Vec::new();
    for config in configs {
        nodes.push(TestNode::spawn(config).await);
    }
    let ids: Vec<EndpointId> = nodes.iter().map(TestNode::id).collect();
    let members: Vec<Member> = nodes
        .into_iter()
        .zip(rules)
        .map(|(node, rule)| {
            let options = match rule {
                Some(rule) => PeerGroupOptions::default()
                    .with_site_forwarding(true)
                    .with_ingress(rule.ingress)
                    .with_forwarded(rule.forwarded)
                    .with_site_rule(rule),
                None => PeerGroupOptions::default(),
            };
            let group = node
                .node
                .peer_group_with(ROOT, options)
                .expect("a peer group");
            group.set_members(ids.iter().copied());
            Member { node, group }
        })
        .collect();
    for from in &members {
        let hint = from.group.local_hint().get();
        // A member with site forwarding off has no hint.
        if hint.is_empty() {
            continue;
        }
        for to in &members {
            if to.id() != from.id() {
                to.group.apply_hint(from.id(), &hint).expect("a valid hint");
            }
        }
    }
    members
}

/// Waits until each of `site` admits the others.
async fn admit_each_other(site: &[&Member]) {
    eventually("the site's members admit each other", || {
        site.iter().all(|member| {
            let admitted = member.group.site().get().members;
            site.iter()
                .filter(|other| other.id() != member.id())
                .all(|other| admitted.contains(&other.id()))
        })
    })
    .await;
}

/// Waits until each of `site` admits the others, and returns the index of the one that pulls `remote`.
async fn settled(site: &[&Member], remote: EndpointId) -> usize {
    admit_each_other(site).await;
    let ingress: Vec<usize> = (0..site.len())
        .filter(|n| site[*n].pulls().contains(&remote))
        .collect();
    assert_eq!(ingress.len(), 1, "one ingress for the remote member");
    ingress[0]
}

/// Returns the peer of the session serving `read`.
fn served_by(read: &Subscription) -> Option<EndpointId> {
    read.session().map(|session| session.peer())
}

/// Reports whether `member` holds a session with `peer`.
fn has_session(member: &Member, peer: EndpointId) -> bool {
    member
        .node
        .node
        .sessions()
        .get()
        .iter()
        .any(|session| session.peer() == peer)
}

async fn shutdown(members: Vec<Member>) {
    for member in members {
        member.node.shutdown().await;
    }
}

/// Three members at one site read a remote member's camera, and only the ingress pulls it.
#[tokio::test]
#[traced_test]
async fn a_site_reads_a_remote_member_through_one_ingress() {
    let members = members(vec![
        Some(Lab::at("lab")),
        Some(Lab::at("lab")),
        Some(Lab::at("lab")),
        Some(Lab::at("home")),
    ])
    .await;
    let (site, carol) = (&members[..3], &members[3]);
    let _cam = publish_from(
        &carol.node.node,
        carol.cam_of(carol.id()),
        carol.group.audience(),
        COUNT_STEP,
    )
    .expect("publish");
    let ingress = settled(&site.iter().collect::<Vec<_>>(), carol.id()).await;
    let path = site[0].cam_of(carol.id());
    let mut reads = Vec::new();
    for (n, member) in site.iter().enumerate() {
        let read = step("a member reads carol", member.node.node.subscribe(&path))
            .await
            .expect("subscribe");
        let expected = match n == ingress {
            true => carol.id(),
            false => site[ingress].id(),
        };
        assert_eq!(served_by(&read), Some(expected), "member {n}");
        let counter = read_counter(&read.broadcast()).await;
        assert!((COUNT_STEP..2 * COUNT_STEP).contains(&counter), "{counter}");
        reads.push(read);
    }
    for (n, member) in site.iter().enumerate() {
        assert_eq!(has_session(member, carol.id()), n == ingress, "member {n}");
    }
    drop(reads);
    shutdown(members).await;
}

/// When the ingress leaves, a read through it moves on and does not end.
#[tokio::test]
#[traced_test]
async fn a_read_moves_on_when_the_ingress_leaves() {
    let mut members = members(vec![
        Some(Lab::at("lab")),
        Some(Lab::at("lab")),
        Some(Lab::at("home")),
    ])
    .await;
    let carol = members.pop().expect("carol");
    let _cam = publish_from(
        &carol.node.node,
        carol.cam_of(carol.id()),
        carol.group.audience(),
        COUNT_STEP,
    )
    .expect("publish");
    let ingress = settled(&members.iter().collect::<Vec<_>>(), carol.id()).await;
    let gone = members.remove(ingress);
    let reader = &members[0];
    let path = reader.cam_of(carol.id());
    let read = step("the reader reads carol", reader.node.node.subscribe(&path))
        .await
        .expect("subscribe");
    assert_eq!(served_by(&read), Some(gone.id()));

    let gone_id = gone.id();
    gone.node.shutdown().await;
    // The application takes the member out, as a room does.
    let left = [reader.id(), carol.id()];
    reader.group.set_members(left);
    carol.group.set_members(left);
    eventually("the read moves to carol", || {
        served_by(&read) == Some(carol.id())
    })
    .await;
    assert_ne!(served_by(&read), Some(gone_id));
    let counter = read_counter(&read.broadcast()).await;
    assert!((COUNT_STEP..2 * COUNT_STEP).contains(&counter), "{counter}");
    members.push(carol);
    shutdown(members).await;
}

/// A read that fell back to the owner moves to the site's ingress once the ingress serves the path.
///
/// Carol refuses the ingress at first, so the read falls back to her, and
/// moves to the ingress once she lets it in.
#[tokio::test]
#[traced_test]
async fn a_read_moves_back_to_the_ingress_once_it_serves() {
    let refused: Arc<Mutex<BTreeSet<EndpointId>>> = Arc::default();
    let carol_policy = {
        let refused = refused.clone();
        policy::from_fn(move |request: &PeerRequest| {
            match refused.lock().expect("poisoned").contains(request.peer()) {
                true => Err(Rejection::new("refused")),
                false => Ok(live()),
            }
        })
    };
    let reader = Lab {
        ingress: false,
        ..Lab::at("lab")
    };
    let members = members_with(
        vec![Some(reader), Some(Lab::at("lab")), Some(Lab::at("home"))],
        vec![
            open(),
            open(),
            with_groups(NodeConfig::default().with_policy(carol_policy)),
        ],
    )
    .await;
    let (reader, ingress, carol) = (&members[0], &members[1], &members[2]);
    // Before the first await, so the ingress never reaches carol before.
    refused.lock().expect("poisoned").insert(ingress.id());
    let _cam = publish_from(
        &carol.node.node,
        carol.cam_of(carol.id()),
        carol.group.audience(),
        COUNT_STEP,
    )
    .expect("publish");
    let site = settled(&[reader, ingress], carol.id()).await;
    assert_eq!(site, 1, "only the ingress pulls");

    let read = step(
        "the reader reads carol",
        reader.node.node.subscribe(reader.cam_of(carol.id())),
    )
    .await
    .expect("subscribe");
    assert_eq!(
        served_by(&read),
        Some(carol.id()),
        "the ingress cannot serve"
    );

    refused.lock().expect("poisoned").clear();
    // The ingress redials carol after its pause, and the read finds it
    // serving at its next probe, which backs off up to 30 seconds.
    tokio::time::timeout(Duration::from_secs(90), async {
        while served_by(&read) != Some(ingress.id()) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("timed out: the read moves to the ingress");
    let counter = read_counter(&read.broadcast()).await;
    assert!((COUNT_STEP..2 * COUNT_STEP).contains(&counter), "{counter}");
    drop(read);
    shutdown(members).await;
}

/// A member the site rule rejects, or a remote one, never publishes a remote member's path.
#[tokio::test]
#[traced_test]
async fn a_member_the_rule_rejects_never_serves_a_forwarded_path() {
    // Alice trusts nobody at her site, so she must read carol and dan directly.
    let mut members = members(vec![
        Some(Lab {
            trusted: Some(BTreeSet::new()),
            ..Lab::at("lab")
        }),
        Some(Lab::at("lab")),
        Some(Lab::at("home")),
        Some(Lab::at("home")),
    ])
    .await;
    let (carol, dan) = (members[2].id(), members[3].id());
    let alice = members.remove(0);
    let _cams: Vec<_> = members[1..]
        .iter()
        .enumerate()
        .map(|(n, member)| {
            publish_from(
                &member.node.node,
                member.cam_of(member.id()),
                member.group.audience(),
                (n as u64 + 1) * COUNT_STEP,
            )
            .expect("publish")
        })
        .collect();
    eventually("eve admits alice", || {
        members[0].group.site().get().members.contains(&alice.id())
    })
    .await;
    assert!(alice.group.site().get().members.is_empty());

    for (owner, n) in [(carol, 1), (dan, 2)] {
        let read = step(
            "alice reads a remote member",
            alice.node.node.subscribe(alice.cam_of(owner)),
        )
        .await
        .expect("subscribe");
        assert_eq!(served_by(&read), Some(owner));
        let counter = read_counter(&read.broadcast()).await;
        assert!((n * COUNT_STEP..(n + 1) * COUNT_STEP).contains(&counter));
    }
    for session in alice.node.node.sessions().get() {
        let grant = session.grant();
        for owner in [carol, dan] {
            if owner != session.peer() {
                assert!(
                    !grant.allows_publish(alice.cam_of(owner).as_str()),
                    "{} may publish {owner}'s path",
                    session.peer().fmt_short()
                );
            }
        }
    }
    members.push(alice);
    shutdown(members).await;
}

/// The ingress refuses a path beneath one it mirrors, so a member at its site cannot use up its reads of the remote member.
///
/// Each such request would otherwise make the ingress read the path from
/// carol and hold a read claim for it, and a node holds only so many claims
/// for one peer.
#[tokio::test]
#[traced_test]
async fn the_ingress_answers_only_the_paths_it_mirrors() {
    let members = members(vec![
        Some(Lab::at("lab")),
        Some(Lab::at("lab")),
        Some(Lab::at("home")),
    ])
    .await;
    let (site, carol) = (&members[..2], &members[2]);
    let cam = carol.cam_of(carol.id());
    let mic = carol.group.path_for(carol.id(), "mic").expect("a path");
    let _cam =
        publish_from(&carol.node.node, &cam, carol.group.audience(), COUNT_STEP).expect("publish");
    let _mic =
        publish_from(&carol.node.node, &mic, carol.group.audience(), COUNT_STEP).expect("publish");
    let ingress = settled(&site.iter().collect::<Vec<_>>(), carol.id()).await;
    let (ingress, reader) = (&site[ingress], &site[1 - ingress]);
    let read = step("the reader reads carol", reader.node.node.subscribe(&cam))
        .await
        .expect("subscribe");
    assert_eq!(served_by(&read), Some(ingress.id()));

    let session = session_with(&reader.node.node, ingress.id()).await;
    let requests = (0..=64).map(|n| {
        let broadcast = session
            .moq()
            .consume_broadcast(format!("{cam}/x{n}"))
            .expect("a broadcast");
        async move {
            let track = broadcast.track("video").expect("track");
            track.subscribe(subscription()).await.map(drop)
        }
    });
    let answers = step(
        "the ingress answers each path beneath carol's camera",
        requests
            .collect::<FuturesUnordered<_>>()
            .collect::<Vec<_>>(),
    )
    .await;
    assert!(answers.iter().all(Result::is_err), "{answers:?}");

    let own = step("the ingress reads carol", ingress.node.node.subscribe(&mic))
        .await
        .expect("the ingress still reads carol");
    assert_eq!(served_by(&own), Some(carol.id()));
    let counter = read_counter(&read.broadcast()).await;
    assert!((COUNT_STEP..2 * COUNT_STEP).contains(&counter), "{counter}");
    shutdown(members).await;
}

/// When the site driver fails, the grants it set go with it.
///
/// The reader's site rule panics on its next check, which must not leave
/// the ingress trusted with carol's spot.
#[tokio::test]
#[traced_test]
async fn a_failed_driver_withdraws_its_grants() {
    let reader = Lab {
        ingress: false,
        ..Lab::at("lab")
    };
    let panics = reader.panics.clone();
    let members = members(vec![
        Some(reader),
        Some(Lab::at("lab")),
        Some(Lab::at("home")),
    ])
    .await;
    let (reader, ingress, carol) = (&members[0], &members[1], &members[2]);
    assert_eq!(settled(&[reader, ingress], carol.id()).await, 1);
    let session = session_with(&reader.node.node, ingress.id()).await;
    let spot = reader.cam_of(carol.id());
    eventually("the reader lets the ingress publish carol's camera", || {
        session.grant().allows_publish(spot.as_str())
    })
    .await;

    panics.store(true, Ordering::Relaxed);
    reader.group.recheck_sites();
    eventually("the grant goes with the driver", || {
        !session.grant().allows_publish(spot.as_str())
    })
    .await;
    eventually("the view clears with the driver", || {
        reader.group.site().get() == SiteView::default()
    })
    .await;
    shutdown(members).await;
}

/// A site rule that panics while the peer group is created fails only that call.
#[tokio::test]
#[traced_test]
async fn a_rule_that_panics_at_creation_leaves_the_node_working() {
    let node = TestNode::spawn(open()).await;
    let rule = Lab::at("lab");
    rule.panics.store(true, Ordering::Relaxed);
    let options = PeerGroupOptions::default()
        .with_site_forwarding(true)
        .with_site_rule(rule);
    let created = panic::catch_unwind(AssertUnwindSafe(|| {
        node.node.peer_group_with(ROOT, options)
    }));
    assert!(created.is_err(), "the rule's panic reaches the caller");
    let group = node
        .node
        .peer_group_with(ROOT, PeerGroupOptions::default())
        .expect("a peer group");
    drop(group);
    node.shutdown().await;
}

/// Each forwarded read serves its own owner's broadcast, and `Via::Direct` reads the owner only.
#[tokio::test]
#[traced_test]
async fn each_forwarded_read_serves_its_own_owner() {
    let members = members(vec![
        Some(Lab::at("lab")),
        Some(Lab::at("lab")),
        Some(Lab::at("home")),
        Some(Lab::at("home")),
    ])
    .await;
    let (site, remote) = members.split_at(2);
    let _cams: Vec<_> = remote
        .iter()
        .enumerate()
        .map(|(n, member)| {
            publish_from(
                &member.node.node,
                member.cam_of(member.id()),
                member.group.audience(),
                (n as u64 + 1) * COUNT_STEP,
            )
            .expect("publish")
        })
        .collect();
    for (n, owner) in remote.iter().enumerate() {
        let ingress = settled(&site.iter().collect::<Vec<_>>(), owner.id()).await;
        let reader = &site[1 - ingress];
        let path = reader.cam_of(owner.id());
        let read = step(
            "the reader reads a remote member",
            reader.node.node.subscribe(&path),
        )
        .await
        .expect("subscribe");
        assert_eq!(served_by(&read), Some(site[ingress].id()));
        let n = n as u64 + 1;
        let counter = read_counter(&read.broadcast()).await;
        assert!(
            (n * COUNT_STEP..(n + 1) * COUNT_STEP).contains(&counter),
            "{counter} is not member {n}'s"
        );
        let direct = step(
            "the reader reads the owner only",
            reader.node.node.subscribe(&path).via(Via::Direct),
        )
        .await
        .expect("subscribe");
        assert_eq!(served_by(&direct), Some(owner.id()));
    }
    shutdown(members).await;
}

/// A `.from` read of a path outside the peer areas reads the owner, never the site's ingress for it.
#[tokio::test]
#[traced_test]
async fn a_from_read_outside_the_peer_areas_never_takes_the_ingress() {
    let members = members(vec![
        Some(Lab::at("lab")),
        Some(Lab::at("lab")),
        Some(Lab::at("home")),
    ])
    .await;
    let (site, carol) = (&members[..2], &members[2]);
    let _cam = publish_from(
        &carol.node.node,
        carol.cam_of(carol.id()),
        carol.group.audience(),
        COUNT_STEP,
    )
    .expect("publish");
    let _main = publish_from(
        &carol.node.node,
        "studio/main",
        Audience::Granted,
        2 * COUNT_STEP,
    )
    .expect("publish");
    let ingress = settled(&site.iter().collect::<Vec<_>>(), carol.id()).await;
    let reader = &site[1 - ingress];
    let forwarded = step(
        "the reader reads carol's camera",
        reader.node.node.subscribe(reader.cam_of(carol.id())),
    )
    .await
    .expect("subscribe");
    assert_eq!(served_by(&forwarded), Some(site[ingress].id()));
    let main = step(
        "the reader reads studio/main from carol",
        reader.node.node.subscribe("studio/main").from(carol.id()),
    )
    .await
    .expect("subscribe");
    assert_eq!(served_by(&main), Some(carol.id()));
    let counter = read_counter(&main.broadcast()).await;
    assert!(
        (2 * COUNT_STEP..3 * COUNT_STEP).contains(&counter),
        "{counter}"
    );
    shutdown(members).await;
}

/// A reader at a site whose other member has site forwarding off reads the remote member directly.
#[tokio::test]
#[traced_test]
async fn mixed_settings_read_directly() {
    let members = members(vec![Some(Lab::at("lab")), None, None]).await;
    let (bob, carol) = (&members[0], &members[2]);
    let _cam = publish_from(
        &carol.node.node,
        carol.cam_of(carol.id()),
        carol.group.audience(),
        COUNT_STEP,
    )
    .expect("publish");
    assert!(members[1].group.local_hint().get().is_empty());
    let read = step(
        "bob reads carol",
        bob.node.node.subscribe(bob.cam_of(carol.id())),
    )
    .await
    .expect("subscribe");
    assert_eq!(served_by(&read), Some(carol.id()));
    assert!(bob.group.site().get().ingress_for.is_empty());
    shutdown(members).await;
}

/// A member with site forwarding off is read directly, never through the ingress of a site that has it on.
///
/// It sends no hint, so it never agreed to have another member serve its
/// broadcasts in its place.
#[tokio::test]
#[traced_test]
async fn a_member_with_site_forwarding_off_is_never_read_through_an_ingress() {
    let members = members(vec![Some(Lab::at("lab")), Some(Lab::at("lab")), None]).await;
    let (site, carol) = (&members[..2], &members[2]);
    let _cam = publish_from(
        &carol.node.node,
        carol.cam_of(carol.id()),
        carol.group.audience(),
        COUNT_STEP,
    )
    .expect("publish");
    admit_each_other(&site.iter().collect::<Vec<_>>()).await;
    for reader in site {
        let read = step(
            "the reader reads carol",
            reader.node.node.subscribe(reader.cam_of(carol.id())),
        )
        .await
        .expect("subscribe");
        assert_eq!(served_by(&read), Some(carol.id()));
        assert!(reader.pulls().is_empty(), "nobody pulls carol");
    }
    shutdown(members).await;
}

/// A member at another site that does not let itself be forwarded is read directly, though its hint names its site.
#[tokio::test]
#[traced_test]
async fn a_member_not_forwarded_is_never_read_through_an_ingress() {
    let home = Lab {
        forwarded: false,
        ..Lab::at("home")
    };
    let members = members(vec![Some(Lab::at("lab")), Some(Lab::at("lab")), Some(home)]).await;
    let (site, carol) = (&members[..2], &members[2]);
    let _cam = publish_from(
        &carol.node.node,
        carol.cam_of(carol.id()),
        carol.group.audience(),
        COUNT_STEP,
    )
    .expect("publish");
    admit_each_other(&site.iter().collect::<Vec<_>>()).await;
    for reader in site {
        let read = step(
            "the reader reads carol",
            reader.node.node.subscribe(reader.cam_of(carol.id())),
        )
        .await
        .expect("subscribe");
        assert_eq!(served_by(&read), Some(carol.id()));
        assert!(reader.pulls().is_empty(), "nobody pulls carol");
    }
    shutdown(members).await;
}

/// When the reader leaves the ingress's plan, the ingress stops pulling the remote member's broadcast.
///
/// Carol refuses the reader, so only the ingress pulls from her.
#[tokio::test]
#[traced_test]
async fn the_pull_stops_when_the_reader_leaves_the_plan() {
    let refused: Arc<Mutex<BTreeSet<EndpointId>>> = Arc::default();
    let carol_policy = {
        let refused = refused.clone();
        policy::from_fn(move |request: &PeerRequest| {
            match refused.lock().expect("poisoned").contains(request.peer()) {
                true => Err(Rejection::new("refused")),
                false => Ok(live()),
            }
        })
    };
    let members = members_with(
        vec![
            Some(Lab::at("lab")),
            Some(Lab::at("lab")),
            Some(Lab::at("home")),
        ],
        vec![
            open(),
            open(),
            with_groups(NodeConfig::default().with_policy(carol_policy)),
        ],
    )
    .await;
    let (site, carol) = (&members[..2], &members[2]);
    let ingress = settled(&site.iter().collect::<Vec<_>>(), carol.id()).await;
    let (ingress, reader) = (&site[ingress], &site[1 - ingress]);
    refused.lock().expect("poisoned").insert(reader.id());

    let publication: Publication = carol
        .node
        .node
        .publish_at(carol.cam_of(carol.id()).as_str())
        .audience(carol.group.audience())
        .build()
        .expect("publish");
    let mut track = publication
        .broadcast()
        .create_track("video", track::Info::default().with_max_age(MAX_AGE))
        .expect("a track");
    let demand = track.demand();
    let _writer = AbortOnDropHandle::new(tokio::spawn(async move {
        for n in COUNT_STEP.. {
            let frame = moq_net::frame::Frame::new(
                moq_net::Timestamp::unscaled(n),
                Bytes::from(n.to_be_bytes().to_vec()),
            );
            if track.write_frame(frame).is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }));

    let read = step(
        "the reader reads carol",
        reader.node.node.subscribe(reader.cam_of(carol.id())),
    )
    .await
    .expect("subscribe");
    assert_eq!(served_by(&read), Some(ingress.id()));
    read_counter(&read.broadcast()).await;
    let _reading = reading(&read.broadcast()).await;
    assert!(demand.wanted(), "the ingress pulls carol");

    // The ingress's application takes the reader out, which leaves the
    // ingress nobody at its site to pull carol for.
    ingress.group.set_members([ingress.id(), carol.id()]);
    eventually("the ingress stops pulling carol", || !demand.wanted()).await;
    drop(read);
    shutdown(members).await;
}
