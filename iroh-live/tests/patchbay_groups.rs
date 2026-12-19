//! Measures what a peer group with site forwarding sends across each site's egress.
//!
//! Two sites sit behind their own NAT: L with members A, B and C, and M with
//! D and E. Each member publishes 500 kbit/s and reads every other member.
//! With site forwarding on, each broadcast should cross each WAN link once,
//! and the control run with it off pulls one copy per reader. The default
//! site rule must find the members behind one NAT.
//!
//! Linux only, built on unprivileged user namespaces. Run with
//! `cargo make test-patchbay`, which includes the ignored tests.

#![cfg(target_os = "linux")]

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use iroh::{
    Endpoint, EndpointId, RelayMode, RelayUrl, TransportAddr, address_lookup::MemoryLookup,
    protocol::Router,
};
use iroh_live::{
    MinimalPreset, Node, NodeConfig, PeerArea, PeerGroup, Publication, Subscription,
    moq_net::{self, Path, Timescale, Timestamp, track},
    node::site::PeerGroupOptions,
};
use iroh_relay::{
    RelayConfig, RelayMap, RelayQuicConfig,
    server::{
        CertConfig, QuicConfig, RelayConfig as RelayServerConfig, Server, ServerConfig, TlsConfig,
        testing::self_signed_tls_certs_and_config,
    },
    tls::CaTlsConfig,
};
use n0_future::{StreamExt, task::AbortOnDropHandle};
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;
use patchbay::{Ipv6Profile, Lab, Nat, RouterPreset, event::parse_proc_net_dev};
use tracing::info;

/// Sets up the user namespace the lab needs.
///
/// Unshare needs a single-threaded process. The test harness starts threads
/// before any test runs, so this runs from `.init_array`.
#[ctor::ctor(unsafe)]
fn patchbay_init() {
    // A failure surfaces again when a test builds its lab, which cannot
    // start without the namespace.
    let _ = patchbay::init_userns();
}

/// The peer group's root, in the group's peer area that [`config`] declares.
const ROOT: &str = "groups/party";

/// Returns the config of a member's node, which declares `groups/{group}/{peer}`.
fn config() -> NodeConfig {
    NodeConfig::default()
        .with_peer_area(PeerArea::per_group("groups".parse().expect("a prefix")))
        .expect("apart from live")
}

/// The bytes per second each member publishes: 500 kbit/s.
const RATE: u64 = 500_000 / 8;

/// How many frames each member writes per second, in one group per second.
const FRAMES_PER_SECOND: u64 = 25;

/// How long any one wait may take.
const TIMEOUT: Duration = Duration::from_secs(60);

/// How long the traffic runs before the measurement starts.
const WARMUP: Duration = Duration::from_secs(5);

/// How long the measurement runs.
const WINDOW: Duration = Duration::from_secs(10);

/// How much above the expected copies the site forwarding run may send, for headers and control traffic.
const SLACK: f64 = 1.3;

/// How many members each site has: L first, then M.
const SITES: [usize; 2] = [3, 2];

/// The bytes a WAN interface moved during the window, in each direction.
#[derive(Debug, Clone, Copy)]
struct Wan {
    up: u64,
    down: u64,
}

impl Wan {
    /// Returns the copies of one broadcast the bytes amount to, up and down.
    fn copies(self) -> (f64, f64) {
        let copy = (RATE * WINDOW.as_secs()) as f64;
        (self.up as f64 / copy, self.down as f64 / copy)
    }
}

/// One member: its node, peer group, publication writer and readers.
struct Member {
    node: Node,
    group: PeerGroup,
    _router: Router,
    /// Ends the member's broadcast when dropped.
    _publication: Publication,
    _writer: AbortOnDropHandle<()>,
    readers: Vec<(EndpointId, Arc<AtomicU64>, AbortOnDropHandle<()>)>,
}

/// Starts an iroh relay with QUIC address discovery, bound to every address of the device.
async fn relay_server(ip: Ipv4Addr) -> (Server, RelayMap) {
    let (_certs, server_config) = self_signed_tls_certs_and_config();
    let tls = TlsConfig::new(
        (Ipv4Addr::UNSPECIFIED, 0),
        CertConfig::Manual { server_config },
    );
    let mut relay = RelayServerConfig::new((Ipv4Addr::UNSPECIFIED, 0));
    relay.tls = Some(tls);
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    config.quic = Some(QuicConfig::new((Ipv4Addr::UNSPECIFIED, 0)));
    let server = Server::spawn(config).await.expect("relay server");
    let port = server.https_addr().expect("https").port();
    let url: RelayUrl = format!("https://{}", SocketAddr::from((ip, port)))
        .parse()
        .expect("a relay url");
    let quic = server
        .quic_addr()
        .map(|addr| RelayQuicConfig::new(addr.port()));
    (server, RelayConfig::new(url, quic).into())
}

/// Binds an endpoint on the relay `relays`, which it trusts without checking certificates.
async fn bind(relays: RelayMap, lookup: MemoryLookup) -> Endpoint {
    let endpoint = Endpoint::builder(MinimalPreset)
        .relay_mode(RelayMode::Custom(relays))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .address_lookup(lookup)
        .bind()
        .await
        .expect("bind");
    tokio::time::timeout(TIMEOUT, endpoint.online())
        .await
        .expect("the endpoint came online");
    endpoint
}

/// Returns the path member `id` publishes at.
fn cam(id: EndpointId) -> Path {
    Path::new(&format!("{ROOT}/{id}/cam")).expect("a path")
}

/// Writes [`RATE`] bytes per second into a track of `broadcast`.
fn write(broadcast: &moq_net::broadcast::Producer) -> AbortOnDropHandle<()> {
    let info = track::Info::default().with_timescale(Timescale::MILLI);
    let mut track = broadcast.create_track("data", info).expect("a track");
    let frame = vec![0u8; (RATE / FRAMES_PER_SECOND) as usize];
    AbortOnDropHandle::new(tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(1000 / FRAMES_PER_SECOND));
        for n in 0u64.. {
            tick.tick().await;
            // Counted rather than read from the clock: a late tick runs at
            // once, and the frames' timestamps have to keep growing.
            let at = Timestamp::from_millis(n * 1000 / FRAMES_PER_SECOND).expect("a time");
            if let Err(err) = track.write_frame(moq_net::frame::Frame::new(at, frame.clone())) {
                info!(error = %err, "the writer stopped");
                return;
            }
        }
    }))
}

/// Counts the bytes that arrive on `subscription`, following it to whatever serves it.
fn read(subscription: Subscription, bytes: Arc<AtomicU64>) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(async move {
        let mut broadcasts = subscription.broadcasts();
        // Replaced, and so aborted, when the read moves to another broadcast.
        let mut _reading = None;
        while let Some(broadcast) = broadcasts.next().await {
            let bytes = bytes.clone();
            let path = subscription.path().clone();
            _reading = Some(AbortOnDropHandle::new(tokio::spawn(async move {
                let track = match broadcast.track("data") {
                    Ok(track) => track,
                    Err(err) => {
                        return info!(%path, error = %err, "the broadcast has no data track");
                    }
                };
                let mut subscriber = match track.subscribe(track::Subscription::default()).await {
                    Ok(subscriber) => subscriber,
                    Err(err) => {
                        return info!(%path, error = %err, "subscribing to the data track failed");
                    }
                };
                loop {
                    match subscriber.recv_group().await {
                        Ok(Some(mut group)) => {
                            while let Ok(Some(frame)) = group.read_frame().await {
                                bytes.fetch_add(frame.payload.len() as u64, Ordering::Relaxed);
                            }
                        }
                        Ok(None) => return info!(%path, "the data track ended"),
                        Err(err) => return info!(%path, error = %err, "the data track failed"),
                    }
                }
            })));
        }
    }))
}

/// Subscribes `node` to `peer`'s broadcast, dialing again if a dial fails.
///
/// A dial across two NATs fails now and then in the lab.
async fn subscribe(node: &Node, peer: EndpointId) -> Subscription {
    let mut attempts = 0;
    loop {
        attempts += 1;
        let subscribed = tokio::time::timeout(TIMEOUT, node.subscribe(cam(peer)))
            .await
            .expect("subscribed in time");
        match subscribed {
            Ok(subscription) => return subscription,
            Err(err) if attempts < 3 => info!(error = %err, attempts, "subscribe failed, retrying"),
            Err(err) => panic!("subscribe to {}: {err:#}", peer.fmt_short()),
        }
    }
}

/// Returns the bytes the router's WAN interface has received and sent so far.
fn wan_counters(router: &patchbay::Router) -> Wan {
    let wan = router.interfaces()[0].name().to_owned();
    let counters = router
        .run_sync(move || {
            let text = std::fs::read_to_string("/proc/net/dev")?;
            Ok(parse_proc_net_dev(&text))
        })
        .expect("read the router's counters");
    let wan = counters
        .into_iter()
        .find(|counters| counters.iface == wan)
        .expect("the WAN interface");
    Wan {
        up: wan.tx_bytes,
        down: wan.rx_bytes,
    }
}

/// Builds the two sites, runs the peer group, and returns what crossed the WAN links of L and M.
async fn measure(site_forwarding: bool) -> [Wan; 2] {
    let lab = Lab::new().await.expect("a lab");
    let ix = lab.add_router("ix").build().await.expect("the ix router");
    let relay_device = lab
        .add_device("relay")
        .uplink(ix.id())
        .build()
        .await
        .expect("the relay device");
    let relay_ip = relay_device.ip().expect("the relay's address");
    let (relay, relays) = relay_device
        .spawn(move |_| relay_server(relay_ip))
        .expect("spawn the relay")
        .await
        .expect("the relay task");

    let mut routers = Vec::new();
    let lookup = MemoryLookup::new();
    let mut endpoints = Vec::new();
    for (site, size) in SITES.into_iter().enumerate() {
        let router = lab
            .add_router(&format!("site{site}"))
            .nat(Nat::Moderate)
            .build()
            .await
            .expect("a site router");
        for n in 0..size {
            let device = lab
                .add_device(&format!("site{site}-{n}"))
                .uplink(router.id())
                .build()
                .await
                .expect("a device");
            let (relays, lookup) = (relays.clone(), lookup.clone());
            let endpoint = device
                .spawn(move |_| bind(relays, lookup))
                .expect("spawn the bind")
                .await
                .expect("the bind task");
            endpoints.push((site, endpoint));
        }
        routers.push(router);
    }
    for (_, endpoint) in &endpoints {
        lookup.add_endpoint_info(endpoint.addr());
    }
    let ids: Vec<EndpointId> = endpoints
        .iter()
        .map(|(_, endpoint)| endpoint.id())
        .collect();

    let mut members = Vec::new();
    for (_, endpoint) in &endpoints {
        let node = Node::new(endpoint.clone(), config());
        let router = node.mount(Router::builder(endpoint.clone())).spawn();
        let group = node
            .peer_group_with(
                ROOT,
                PeerGroupOptions::default().with_site_forwarding(site_forwarding),
            )
            .expect("a peer group");
        group.set_members(ids.iter().copied());
        let publication: Publication = group.publish("cam").build().expect("publish");
        let writer = write(publication.broadcast());
        members.push(Member {
            node,
            group,
            _router: router,
            _publication: publication,
            _writer: writer,
            readers: Vec::new(),
        });
    }

    if site_forwarding {
        let sites: Vec<usize> = endpoints.iter().map(|(site, _)| *site).collect();
        tokio::time::timeout(TIMEOUT, async {
            loop {
                // The hints change once each member learns its public
                // address, so the lab hands them around until the plans settle.
                for from in &members {
                    let hint = from.group.local_hint().get();
                    for to in &members {
                        if to.node.id() != from.node.id() {
                            to.group.apply_hint(from.node.id(), &hint).ok();
                        }
                    }
                }
                let settled = members.iter().enumerate().all(|(n, member)| {
                    let same_site = sites.iter().filter(|site| **site == sites[n]).count() - 1;
                    member.group.site().get().members.len() == same_site
                });
                if settled {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the plans settled");
        info!("plans settled");
    }

    for viewer in 0..members.len() {
        for publisher in (0..members.len()).filter(|&n| n != viewer) {
            let peer = ids[publisher];
            let subscription = subscribe(&members[viewer].node, peer).await;
            let bytes = Arc::new(AtomicU64::new(0));
            let reader = read(subscription, bytes.clone());
            members[viewer].readers.push((peer, bytes, reader));
        }
    }

    tokio::time::sleep(WARMUP).await;
    let before = [wan_counters(&routers[0]), wan_counters(&routers[1])];
    let received: Vec<Vec<u64>> = members
        .iter()
        .map(|member| {
            member
                .readers
                .iter()
                .map(|(_, bytes, _)| bytes.load(Ordering::Relaxed))
                .collect()
        })
        .collect();
    tokio::time::sleep(WINDOW).await;
    let after = [wan_counters(&routers[0]), wan_counters(&routers[1])];

    // Prints every read before checking them, so a failure shows whether one
    // read is missing or the whole lab fell behind on a busy machine.
    let reads: Vec<(EndpointId, EndpointId, u64)> = members
        .iter()
        .zip(received)
        .flat_map(|(member, before)| {
            let reader = member.node.id();
            member
                .readers
                .iter()
                .zip(before)
                .map(move |((peer, bytes, _), before)| {
                    (reader, *peer, bytes.load(Ordering::Relaxed) - before)
                })
        })
        .collect();
    let copy = RATE * WINDOW.as_secs();
    for (reader, peer, got) in &reads {
        let copies = *got as f64 / copy as f64;
        println!(
            "site forwarding {site_forwarding}: {} read {copies:.2} copies from {}",
            reader.fmt_short(),
            peer.fmt_short()
        );
    }
    for (reader, peer, got) in reads {
        assert!(
            got > copy / 2,
            "{} read {got} bytes from {} in the window",
            reader.fmt_short(),
            peer.fmt_short()
        );
    }
    let pulled: BTreeSet<EndpointId> = members
        .iter()
        .flat_map(|member| member.group.site().get().ingress_for)
        .collect();
    info!(site_forwarding, pulled = pulled.len(), "measured");

    for member in &members {
        member.node.shutdown().await;
    }
    drop(relay);
    [0, 1].map(|n| Wan {
        up: after[n].up - before[n].up,
        down: after[n].down - before[n].down,
    })
}

#[tokio::test]
#[traced_test]
#[ignore = "builds a network lab, run with cargo make test-patchbay"]
async fn site_forwarding_sends_each_broadcast_across_a_site_egress_once() {
    let [l, m] = measure(true).await;
    let [plain_l, plain_m] = measure(false).await;
    let (l_up, l_down) = l.copies();
    let (m_up, m_down) = m.copies();
    let (plain_l_up, plain_l_down) = plain_l.copies();
    let (plain_m_up, plain_m_down) = plain_m.copies();
    info!(
        l_up,
        l_down,
        m_up,
        m_down,
        plain_l_up,
        plain_l_down,
        plain_m_up,
        plain_m_down,
        "WAN copies of one broadcast, site forwarding on and off"
    );
    println!(
        "copies on:  L up {l_up:.2} down {l_down:.2}, M up {m_up:.2} down {m_down:.2}\n\
         copies off: L up {plain_l_up:.2} down {plain_l_down:.2}, M up {plain_m_up:.2} down {plain_m_down:.2}"
    );

    // Without site forwarding, each of the six cross-site pairs carries its own copy each way.
    for (what, copies) in [
        ("L up", plain_l_up),
        ("L down", plain_l_down),
        ("M up", plain_m_up),
        ("M down", plain_m_down),
    ] {
        assert!(
            copies > 6.0 * 0.9,
            "control {what}: {copies:.2} copies, expected 6"
        );
    }
    // With site forwarding, L sends A, B and C once and receives D and E once.
    for (what, copies, expected) in [
        ("L up", l_up, 3.0),
        ("L down", l_down, 2.0),
        ("M up", m_up, 2.0),
        ("M down", m_down, 3.0),
    ] {
        assert!(
            copies < expected * SLACK,
            "{what}: {copies:.2} copies, expected about {expected}"
        );
        assert!(
            copies > expected * 0.9,
            "{what}: {copies:.2} copies, expected about {expected}"
        );
    }
}

/// Members of a dual-stack LAN share a site over the IPv6 path iroh prefers between them.
///
/// The LAN's router translates IPv4 and routes a global IPv6 `/64`, as many
/// home routers do, so the members name their site from the router's public
/// IPv4 address while their sessions with each other run between their
/// global IPv6 addresses.
#[tokio::test]
#[traced_test]
#[ignore = "builds a network lab, run with cargo make test-patchbay"]
async fn members_of_a_dual_stack_lan_share_a_site_over_ipv6() {
    let lab = Lab::builder()
        .outdir_from_env()
        .ipv6_profile(Ipv6Profile::Deterministic)
        .build()
        .await
        .expect("a lab");
    let ix = lab.add_router("ix").build().await.expect("the ix router");
    let relay_device = lab
        .add_device("relay")
        .uplink(ix.id())
        .build()
        .await
        .expect("the relay device");
    let relay_ip = relay_device.ip().expect("the relay's address");
    let (_relay, relays) = relay_device
        .spawn(move |_| relay_server(relay_ip))
        .expect("spawn the relay")
        .await
        .expect("the relay task");
    // The public preset gives the LAN a global IPv6 prefix; IPv4 stays private behind a NAT.
    let router = lab
        .add_router("home")
        .preset(RouterPreset::Public)
        .nat(Nat::Moderate)
        .downstream_cidr("192.168.50.0/24".parse().expect("a cidr"))
        .build()
        .await
        .expect("the home router");
    let lookup = MemoryLookup::new();
    let mut members = Vec::new();
    for n in 0..2 {
        let device = lab
            .add_device(&format!("home-{n}"))
            .uplink(router.id())
            .build()
            .await
            .expect("a device");
        let ip6 = device.ip6().expect("a global IPv6 address");
        assert_eq!(ip6.segments()[0] & 0xe000, 0x2000, "{ip6} is global");
        let (relays, bind_lookup) = (relays.clone(), lookup.clone());
        let endpoint = device
            .spawn(move |_| bind(relays, bind_lookup))
            .expect("spawn the bind")
            .await
            .expect("the bind task");
        lookup.add_endpoint_info(endpoint.addr());
        members.push((endpoint, ip6));
    }
    let ids: Vec<EndpointId> = members.iter().map(|(endpoint, _)| endpoint.id()).collect();
    let mut nodes = Vec::new();
    for (endpoint, ip6) in &members {
        let node = Node::new(endpoint.clone(), config());
        let router = node.mount(Router::builder(endpoint.clone())).spawn();
        let group = node
            .peer_group_with(ROOT, PeerGroupOptions::default().with_site_forwarding(true))
            .expect("a peer group");
        group.set_members(ids.iter().copied());
        nodes.push((node, group, router, *ip6));
    }

    // Returns the remote IP of the path `node`'s session with `peer` sends on, if one is open.
    let selected = |node: &Node, peer: EndpointId| {
        let session = node
            .sessions()
            .get()
            .into_iter()
            .find(|session| session.peer() == peer)?;
        let paths = session.connection().paths();
        let path = paths.iter().find(|path| path.is_selected())?;
        match path.remote_addr() {
            TransportAddr::Ip(addr) => Some(addr.ip()),
            _ => None,
        }
    };
    tokio::time::timeout(TIMEOUT, async {
        loop {
            // The hints change once each member learns its public address.
            for (from, (node, group, ..)) in nodes.iter().enumerate() {
                let hint = group.local_hint().get();
                let (_, to, ..) = &nodes[1 - from];
                to.apply_hint(node.id(), &hint).ok();
            }
            let admitted = nodes.iter().enumerate().all(|(n, (node, group, ..))| {
                let (peer, .., peer_ip6) = &nodes[1 - n];
                group.site().get().members.contains(&peer.id())
                    && selected(node, peer.id()) == Some(IpAddr::V6(*peer_ip6))
            });
            if admitted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the members admitted each other over their global IPv6 path");

    for (node, ..) in &nodes {
        node.shutdown().await;
    }
}
