//! Helpers for tests that run nodes on endpoints in one process.
//!
//! The endpoints find each other through one in-memory address lookup, so no
//! test needs an iroh relay server or DNS.
//!
//! Built with the `test-util` feature, for the tests of this crate and the
//! crates built on it. The helpers panic on failure, and may change in any
//! release.

use std::{future::IntoFuture, sync::OnceLock, time::Duration};

use iroh::{
    Endpoint, EndpointId,
    address_lookup::MemoryLookup,
    protocol::{Router, RouterBuilder},
};
use moq_net::{Path, Prefix, Prefixes, announce};
use n0_watcher::Watcher as _;

use crate::{Error, Grant, Node, NodeConfig, PeerArea, Session, policy::Open};

/// The default bound of [`step`] and [`eventually`].
///
/// Generous, because a test suite shares the machine with other work.
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// Returns the address lookup that every [`endpoint`] of the process shares.
pub fn lookup() -> &'static MemoryLookup {
    static LOOKUP: OnceLock<MemoryLookup> = OnceLock::new();
    LOOKUP.get_or_init(MemoryLookup::new)
}

/// Binds an endpoint that the other test endpoints can dial.
///
/// # Panics
///
/// Panics if the endpoint fails to bind.
pub async fn endpoint() -> Endpoint {
    let endpoint = Endpoint::builder(crate::MinimalPreset)
        .address_lookup(lookup().clone())
        .bind()
        .await
        .expect("failed to bind endpoint");
    lookup().add_endpoint_info(endpoint.addr());
    endpoint
}

/// Awaits `future`, and fails with `what` after [`TIMEOUT`].
///
/// # Panics
///
/// Panics if `future` does not complete within [`TIMEOUT`].
pub async fn step<T>(what: &str, future: impl IntoFuture<Output = T>) -> T {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// Polls `condition` until it holds, and fails with `what` after [`TIMEOUT`].
///
/// # Panics
///
/// Panics if `condition` does not hold within [`TIMEOUT`].
pub async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    step(what, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// Returns the announcement in `event`, and whether it says the path is present.
///
/// # Panics
///
/// Panics on an event moq added after these helpers were written.
#[must_use]
pub fn announcement(event: &announce::Event) -> (&announce::Announce, bool) {
    match event {
        announce::Event::Present(announce) => (announce, true),
        announce::Event::Absent(announce) => (announce, false),
        other => panic!("an announce event this helper does not know: {other:?}"),
    }
}

/// Waits until `updates` announces `path`, and fails after [`TIMEOUT`].
///
/// A cursor coalesces an announcement it has not handed out with its
/// retraction, so wait for this before [`retracted`].
///
/// # Panics
///
/// Panics if `updates` ends, or `path` is not announced within [`TIMEOUT`].
pub async fn announced(updates: &mut announce::Consumer, path: &str) {
    wait_for_announcement(updates, path, true).await;
}

/// Waits until `updates` retracts `path`, and fails after [`TIMEOUT`].
///
/// # Panics
///
/// Panics if `updates` ends, or `path` is not retracted within [`TIMEOUT`].
pub async fn retracted(updates: &mut announce::Consumer, path: &str) {
    wait_for_announcement(updates, path, false).await;
}

/// Waits until `updates` says `path` is `active`, or is not.
async fn wait_for_announcement(updates: &mut announce::Consumer, path: &str, active: bool) {
    step(&format!("{path} announced: {active}"), async {
        loop {
            let event = updates.next().await.expect("origin closed");
            let (announce, now_active) = announcement(&event);
            if announce.prefix.as_str() == path && now_active == active {
                return;
            }
        }
    })
    .await;
}

/// Waits until `node`'s route table routes `path`, whichever link brought it, and fails after [`TIMEOUT`].
///
/// # Panics
///
/// Panics if no route serves `path` within [`TIMEOUT`].
pub async fn routed(node: &Node, path: &str) {
    step("the route table routes the path", async {
        while node.route_table().request(path, None).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

/// Waits until `node` holds a session with `peer`, and returns it.
///
/// Waits without a bound. Wrap it in [`step`].
///
/// # Panics
///
/// Panics if the watcher of `node`'s sessions disconnects first.
pub async fn session_with(node: &Node, peer: EndpointId) -> Session {
    let mut sessions = node.sessions();
    loop {
        if let Some(session) = sessions
            .get()
            .into_iter()
            .find(|session| session.peer() == peer)
        {
            return session;
        }
        sessions.updated().await.expect("the node is alive");
    }
}

/// A node mounted on a router, on an [`endpoint`].
#[derive(Debug)]
pub struct TestNode {
    /// The endpoint the node runs on.
    pub endpoint: Endpoint,
    /// The node, mounted on [`router`](Self::router).
    pub node: Node,
    /// The router that accepts the node's protocols.
    pub router: Router,
}

impl TestNode {
    /// Spawns a node with `config`, mounted on a router.
    pub async fn spawn(config: NodeConfig) -> Self {
        Self::spawn_with(config, |_, router| router).await
    }

    /// Spawns a node whose policy lets every peer read everything and publish at its spot in `live`.
    pub async fn open() -> Self {
        let live: Prefix = crate::peer_area::LIVE.parse().expect("a prefix");
        Self::open_publishing(Prefixes::from(live)).await
    }

    /// Spawns a node whose policy lets every peer read everything and publish under `publish`.
    ///
    /// The node refuses every session if `publish` lies above a peer area.
    pub async fn open_publishing(publish: Prefixes) -> Self {
        let policy = Open(Grant::publish_under(publish));
        Self::spawn(NodeConfig::default().with_policy(policy)).await
    }

    /// Spawns a node with `config`, and lets `mount` add protocols to its router.
    pub async fn spawn_with(
        config: NodeConfig,
        mount: impl FnOnce(&Node, RouterBuilder) -> RouterBuilder,
    ) -> Self {
        let endpoint = endpoint().await;
        let node = Node::new(endpoint.clone(), config);
        let router = mount(&node, node.mount(Router::builder(endpoint.clone()))).spawn();
        Self {
            endpoint,
            node,
            router,
        }
    }

    /// Returns the endpoint id of the node.
    #[must_use]
    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Shuts the router down, which shuts the node down and closes the endpoint.
    ///
    /// # Panics
    ///
    /// Panics if the router task panicked.
    pub async fn shutdown(&self) {
        self.router.shutdown().await.expect("router task panicked");
    }
}

/// Returns `config` with `groups/{group}/{peer}` declared beside its peer areas, so peer groups may live at `groups/<name>`.
///
/// # Panics
///
/// Panics if `config` declares a peer area that overlaps `groups`.
#[must_use]
pub fn with_groups(config: NodeConfig) -> NodeConfig {
    let groups = PeerArea::per_group("groups".parse().expect("a prefix"));
    config
        .with_peer_area(groups)
        .expect("groups lies apart from the other peer areas")
}

/// A claim that [`claim`] took, which lets its peer publish its path until it drops.
#[derive(Debug)]
pub struct HeldClaim(
    #[allow(dead_code, reason = "held for its drop")] Option<crate::claim::PathClaim>,
);

/// Lets `peer` publish `path` into `node`, as a read of the path does.
///
/// For `node` itself, and for a path `peer` may not claim, it holds nothing.
///
/// # Errors
///
/// Fails with [`Error::NotGranted`] once the peer holds 64 claimed paths or
/// 16 KiB of them, and with [`Error::ShutDown`] once the node has shut down.
pub fn claim(node: &Node, peer: iroh::EndpointId, path: &Path) -> Result<HeldClaim, Error> {
    node.claim_path(peer, path).map(HeldClaim)
}
