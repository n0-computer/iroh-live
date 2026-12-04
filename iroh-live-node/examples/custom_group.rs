//! Two members of a peer group in one process, with a channel of their own.
//!
//! A peer group needs its member list from the application, and with
//! forwarding on, the members' hints too. Here a `tokio::sync::broadcast`
//! channel stands in for the application's own messages: each member sends
//! its id and each new hint, and hands what the other sends to its peer
//! group. A real application uses whatever already reaches every member,
//! such as a server or gossip.
//!
//! Each member publishes `cam` into the peer group, at `party/<its id>/cam`
//! for the members only, and reads the other's.
//!
//! Run it with `cargo run -p iroh-live-node --example custom_group`.

use std::{collections::BTreeSet, time::Duration};

use bytes::Bytes;
use iroh::{Endpoint, EndpointId, address_lookup::MemoryLookup, protocol::Router};
use iroh_live_node::{
    MinimalPreset, Node, NodeConfig, Publication, Reach,
    peer_group::{PeerGroup, PeerGroupOptions},
};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watcher;
use tokio::sync::broadcast;

/// What the members tell each other over the application's channel.
#[derive(Debug, Clone)]
enum Message {
    /// A member joined.
    Member(EndpointId),
    /// A member's current peer group hint.
    Hint(Bytes),
}

/// One member: its node, router and peer group, and the task that talks for it.
struct Member {
    node: Node,
    router: Router,
    group: PeerGroup,
    _cam: Publication,
    _channel: AbortOnDropHandle<()>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Both endpoints find each other through one in-memory address lookup.
    let lookup = MemoryLookup::new();
    let (channel, _) = broadcast::channel(64);
    let ada = member(&lookup, &channel).await?;
    let bob = member(&lookup, &channel).await?;

    // Each member reads the other's camera once its peer group lists it.
    for (reader, publisher) in [(&ada, &bob), (&bob, &ada)] {
        let id = publisher.node.id();
        let mut members = reader.group.members();
        while !members.get().contains(&id) {
            members.updated().await?;
        }
        let path = reader.group.path_for(id, "cam")?;
        let subscription = tokio::time::timeout(
            Duration::from_secs(10),
            reader.node.subscribe(path, Reach::Direct(id)),
        )
        .await??;
        println!(
            "{} reads {}",
            reader.node.id().fmt_short(),
            subscription.path()
        );
    }

    for member in [ada, bob] {
        member.router.shutdown().await?;
    }
    Ok(())
}

/// Starts a member that talks to the others over `channel`.
async fn member(
    lookup: &MemoryLookup,
    channel: &broadcast::Sender<Message>,
) -> Result<Member, Box<dyn std::error::Error>> {
    let endpoint = Endpoint::builder(MinimalPreset)
        .address_lookup(lookup.clone())
        .bind()
        .await?;
    lookup.add_endpoint_info(endpoint.addr());
    let node = Node::new(endpoint.clone(), NodeConfig::default());
    let router = node.mount(Router::builder(endpoint)).spawn();

    // The application carries the hints, so the peer group dials no session
    // only to read them.
    let options = PeerGroupOptions::default()
        .with_forwarding(true)
        .with_app_hints();
    let group = node.peer_group("party", options)?;
    // party/<this node's id>/cam, to the members only.
    let cam: Publication = node.publish("cam").to_peer_group(&group).build()?;

    let task = talk(node.id(), group.clone(), channel.clone());
    Ok(Member {
        node,
        router,
        group,
        _cam: cam,
        _channel: AbortOnDropHandle::new(tokio::spawn(task)),
    })
}

/// Announces `own`, sends each new hint of `group`, and applies what the others send.
async fn talk(own: EndpointId, group: PeerGroup, channel: broadcast::Sender<Message>) {
    let mut inbox = channel.subscribe();
    let mut local = group.local_hint();
    let mut members = BTreeSet::new();
    channel.send(Message::Member(own)).ok();
    loop {
        tokio::select! {
            message = inbox.recv() => match message {
                Ok(Message::Member(id)) if id != own => {
                    // Answer a new member, so it learns of this one too.
                    if members.insert(id) {
                        group.set_members(members.iter().copied());
                        channel.send(Message::Member(own)).ok();
                        channel.send(Message::Hint(local.get())).ok();
                    }
                }
                Ok(Message::Hint(hint)) if !hint.is_empty() => {
                    // A member's own hint comes back too, and is refused.
                    if let Ok(signer) = group.apply_hint(&hint) {
                        println!("{} applied the hint of {}", own.fmt_short(), signer.fmt_short());
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            },
            updated = local.updated() => match updated {
                Ok(hint) => {
                    channel.send(Message::Hint(hint)).ok();
                }
                Err(_) => return,
            },
        }
    }
}
