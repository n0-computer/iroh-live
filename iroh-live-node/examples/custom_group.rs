//! A peer group with site forwarding and a site rule of the application's own.
//!
//! Ada, bob and cyd work at the office and dan from home. The [`SiteRule`]
//! names the site after the location and admits colleagues there only over a
//! LAN path, as [`DirectLan`] observes it. The members carry their hints to
//! each other themselves. The office members read dan's camera: one pulls it
//! from dan, and the other two read it from that one.
//!
//! Run it with `cargo run -p iroh-live-node --example custom_group`.

use std::{collections::BTreeSet, time::Duration};

use iroh::{Endpoint, EndpointId, address_lookup::MemoryLookup, protocol::Router};
use iroh_live_node::{
    MinimalPreset, Node, NodeConfig, PeerGroup, Publication,
    site::{DirectLan, LinkView, PeerGroupOptions, SiteContext, SiteId, SiteRule},
};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watcher;

/// The site rule: the members at one location, over a LAN path.
#[derive(Debug)]
struct Location {
    /// Where this member works.
    name: &'static str,
    /// The members the application lists at the same location.
    colleagues: BTreeSet<EndpointId>,
}

impl SiteRule for Location {
    fn local_site(&self, ctx: &SiteContext<'_>) -> Option<SiteId> {
        Some(SiteId::named(ctx.root(), self.name))
    }

    fn shares_site(&self, peer: EndpointId, link: &LinkView<'_>, ctx: &SiteContext<'_>) -> bool {
        // The hints only say which members plan together. Whom this node
        // reads through, and whom it serves, the rule decides alone.
        self.colleagues.contains(&peer) && DirectLan.shares_site(peer, link, ctx)
    }
}

/// One member: its node, router and peer group.
struct Member {
    node: Node,
    router: Router,
    group: PeerGroup,
    _cam: Publication,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let names = ["ada", "bob", "cyd", "dan"];
    let locations = ["office", "office", "office", "home"];
    // The endpoints find each other through one in-memory address lookup.
    let lookup = MemoryLookup::new();
    let mut endpoints = Vec::new();
    for _ in locations {
        let endpoint = Endpoint::builder(MinimalPreset)
            .address_lookup(lookup.clone())
            .bind()
            .await?;
        lookup.add_endpoint_info(endpoint.addr());
        endpoints.push(endpoint);
    }
    let ids: Vec<EndpointId> = endpoints.iter().map(Endpoint::id).collect();

    let mut members = Vec::new();
    for (n, endpoint) in endpoints.into_iter().enumerate() {
        let colleagues = (0..ids.len())
            .filter(|&other| other != n && locations[other] == locations[n])
            .map(|other| ids[other])
            .collect();
        let rule = Location {
            name: locations[n],
            colleagues,
        };
        // Peer groups live at the roots of a declared group's peer area.
        let config = NodeConfig::default().with_peer_area("groups/{group}/{peer}".parse()?)?;
        let node = Node::new(endpoint.clone(), config);
        let router = node.mount(Router::builder(endpoint)).spawn();
        let options = PeerGroupOptions::default()
            .with_site_forwarding(true)
            .with_site_rule(rule);
        let group = node.peer_group_with("groups/party", options)?;
        group.set_members(ids.iter().copied());
        // groups/party/<this node's id>/cam, to the members only.
        let cam: Publication = group.publish("cam").build()?;
        members.push(Member {
            node,
            router,
            group,
            _cam: cam,
        });
    }
    let _carriers: Vec<_> = members
        .iter()
        .map(|from| {
            let others = members
                .iter()
                .filter(|to| to.node.id() != from.node.id())
                .map(|to| to.group.clone())
                .collect();
            AbortOnDropHandle::new(tokio::spawn(carry_hints(
                from.node.id(),
                from.group.clone(),
                others,
            )))
        })
        .collect();

    // Waits until each office member admits the other two.
    let dan = ids[3];
    for member in &members[..3] {
        let mut site = member.group.site();
        while site.get().members.len() < 2 {
            site.updated().await?;
        }
    }
    let name_of = |id: EndpointId| ids.iter().position(|known| *known == id).map(|n| names[n]);
    for (n, member) in members[..3].iter().enumerate() {
        let path = member.group.path_for(dan, "cam")?;
        let subscription =
            tokio::time::timeout(Duration::from_secs(10), member.node.subscribe(path)).await??;
        let from = subscription
            .session()
            .and_then(|session| name_of(session.peer()));
        println!(
            "{} reads dan's cam from {}",
            names[n],
            from.unwrap_or("nobody")
        );
    }

    for member in members {
        member.router.shutdown().await?;
    }
    Ok(())
}

/// Hands each hint of `member`'s peer group to the `others`, as the application's own messages would.
async fn carry_hints(member: EndpointId, group: PeerGroup, others: Vec<PeerGroup>) {
    let mut hint = group.local_hint();
    loop {
        let current = hint.get();
        for other in &others {
            // Refused while `other` does not list `member` yet.
            other.apply_hint(member, &current).ok();
        }
        if hint.updated().await.is_err() {
            return;
        }
    }
}
