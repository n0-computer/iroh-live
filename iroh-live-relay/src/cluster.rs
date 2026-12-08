//! Cluster links over iroh: relays that exchange broadcasts as moq-relay cluster peers.
//!
//! moq-relay links its cluster peers over QUIC and WebTransport, which it
//! dials and accepts itself. A link between two of these relays runs over
//! iroh instead: the relay with the lower endpoint id dials the other's
//! endpoint with an [`IrohLink`], requesting [`LINK_PATH`], and the other
//! admits the session in [`IrohSessions`](crate::iroh_sessions::IrohSessions)
//! only if it lists the dialer. Both sides run the session as moq-relay runs
//! a peer link: offering every broadcast, hidden ones included, taking the
//! peer's at any path as routes learned on a peer link, and under the
//! `[moq.limits.peer]` limits.

use std::{collections::BTreeSet, sync::Arc};

use iroh::{Endpoint, EndpointId};
use iroh_live_node::IrohLink;
use moq_net::origin::{self, Link};
use moq_relay::cluster::Cluster;
use n0_future::join_all;
use tracing::{info, info_span, warn};

/// The request path of a cluster link, which marks the session as one.
///
/// Named as moq-relay names the path of its LAN cluster dials. A dot keeps it
/// out of every grant's view of announced paths.
pub(crate) const LINK_PATH: &str = ".cluster";

/// Returns whether a session that requested `path` asks for a cluster link.
pub(crate) fn is_link_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    path.trim_start_matches('/') == LINK_PATH
}

/// The relays this relay links to, by endpoint id.
#[derive(Debug, Clone)]
pub(crate) struct Peers {
    /// This relay's endpoint id.
    own: EndpointId,
    /// The listed peers, without this relay.
    peers: Arc<BTreeSet<EndpointId>>,
    /// The `[moq.limits.peer]` session limits a link runs under.
    limits: moq_net::session::Limits,
}

impl Peers {
    /// Returns the peers in `listed` other than `own`, which a link runs with `limits`.
    ///
    /// # Errors
    ///
    /// Fails if `limits.live_edges` is a share of memory that cannot be read.
    pub(crate) fn new(
        own: EndpointId,
        listed: &[EndpointId],
        limits: &moq_relay::limits::Peer,
    ) -> anyhow::Result<Self> {
        if listed.contains(&own) {
            warn!("--cluster-peer lists this relay's own endpoint id, which it skips");
        }
        let peers = listed.iter().copied().filter(|id| *id != own).collect();
        // TODO(upstream): `limits::Peer::resolve` (moq-dev/moq#10666), once
        // moq-relay makes it public. `Relay::load` already refused a zero
        // `live_edges` with it.
        let mut resolved = moq_net::session::Limits::default();
        resolved.announces = limits.announces;
        resolved.live_edges = limits.live_edges.resolve()?;
        Ok(Self {
            own,
            peers: Arc::new(peers),
            limits: resolved,
        })
    }

    /// Returns whether the relay with endpoint id `peer` may link to this one.
    pub(crate) fn admits(&self, peer: &EndpointId) -> bool {
        self.peers.contains(peer)
    }

    /// Returns the peers this relay dials: those with a higher endpoint id than its own.
    ///
    /// The others dial this relay, so each pair of relays has one link.
    fn dialed(&self) -> impl Iterator<Item = EndpointId> + '_ {
        self.peers.iter().copied().filter(|peer| *peer > self.own)
    }

    /// Returns what a link session runs with.
    ///
    /// The handles moq-relay's own peer dials take: the peer is offered every
    /// broadcast, hidden ones included, and what it announces enters the
    /// cluster as routes learned on a peer link.
    // TODO(upstream): `Cluster::peer_link` (moq-dev/moq#10666), once a moq
    // release has it.
    pub(crate) fn link(&self, cluster: &Cluster) -> PeerLink {
        let subscriber = cluster.origin.clone().with_link(Link::Peer);
        PeerLink {
            publisher: subscriber.consume().with_hidden(true),
            subscriber,
            limits: self.limits,
        }
    }
}

/// The origin handles and limits of a cluster link session.
pub(crate) struct PeerLink {
    /// What the link offers the peer.
    pub(crate) publisher: origin::Consumer,
    /// Where the peer's broadcasts enter the cluster.
    pub(crate) subscriber: origin::Producer,
    pub(crate) limits: moq_net::session::Limits,
}

/// The cluster links this relay dials, each kept up until the relay stops.
#[derive(Debug)]
pub(crate) struct Dialed {
    links: Vec<IrohLink>,
}

impl Dialed {
    /// Dials each of `peers` that this relay dials, over `endpoint`.
    ///
    /// Each link redials with backoff while its peer is down or refuses it,
    /// and follows the peer's GOAWAY to a new session.
    pub(crate) fn start(endpoint: &Endpoint, cluster: &Cluster, peers: &Peers) -> Self {
        let links = peers
            .dialed()
            .filter_map(|peer| {
                let span = info_span!("cluster_link", peer = %peer.fmt_short());
                let _entered = span.enter();
                let url = format!("iroh://{peer}/{LINK_PATH}")
                    .parse()
                    .expect("an endpoint id is a valid URL host");
                let link = peers.link(cluster);
                let client = moq_net::Client::new()
                    .with_publisher(link.publisher)
                    .with_subscriber(link.subscriber)
                    .with_limits(link.limits);
                match IrohLink::spawn(endpoint.clone(), url, client) {
                    Ok(link) => {
                        info!("dialing the cluster peer");
                        Some(link)
                    }
                    Err(err) => {
                        warn!(error = %err, "cannot dial the cluster peer");
                        None
                    }
                }
            })
            .collect();
        Self { links }
    }

    /// Closes every link, letting each session tell its peer.
    pub(crate) async fn close(self) {
        join_all(self.links.into_iter().map(IrohLink::close)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_link_path_asks_for_a_link() {
        assert!(is_link_path("/.cluster"));
        assert!(is_link_path(".cluster"));
        assert!(is_link_path("/.cluster?jwt=x"));
        assert!(!is_link_path("/.cluster/x"));
        assert!(!is_link_path("/"));
        assert!(!is_link_path("/live/.cluster"));
    }

    #[test]
    fn one_relay_of_each_pair_dials() {
        let ids: Vec<_> = (0..3)
            .map(|_| iroh::SecretKey::generate().public())
            .collect();
        let limits = moq_relay::limits::Peer::default();
        let dials: usize = ids
            .iter()
            .map(|own| {
                Peers::new(*own, &ids, &limits)
                    .expect("peers")
                    .dialed()
                    .count()
            })
            .sum();
        assert_eq!(dials, 3, "three pairs, one dial each");
        let peers = Peers::new(ids[0], &ids, &limits).expect("peers");
        assert!(!peers.admits(&ids[0]), "a relay does not link to itself");
        assert!(peers.admits(&ids[1]));
    }
}
