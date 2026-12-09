//! The mDNS address lookup that [`EndpointConfig`](crate::EndpointConfig)
//! adds, with the `mdns` feature.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use iroh::{
    Endpoint, EndpointId,
    address_lookup::{
        AddressLookup, AddressLookupBuilder, AddressLookupBuilderError,
        Error as AddressLookupError, Item,
    },
    endpoint::Builder,
    endpoint_info::EndpointData,
};
use iroh_mdns_sd::MdnsAddressLookup;
use n0_future::boxed::BoxStream;
use tracing::{debug, warn};

/// How an endpoint uses mDNS on the local network.
///
/// mDNS lets an endpoint id resolve on a network without internet access.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mdns {
    /// Publishes this endpoint's addresses and resolves others'.
    #[default]
    Announce,
    /// Resolves others without publishing this endpoint.
    Lookup,
    /// Uses no mDNS at all.
    Off,
}

/// Returns `builder` with the mDNS address lookup that `mdns` asks for.
pub(super) fn add_lookup(builder: Builder, mdns: Mdns) -> Builder {
    let announce = match mdns {
        Mdns::Announce => true,
        Mdns::Lookup => false,
        Mdns::Off => return builder,
    };
    builder.address_lookup(MdnsLookupBuilder { announce })
}

/// Starts the mDNS address lookup when the endpoint binds.
///
/// A failure to start mDNS does not fail the bind: the endpoint gets a
/// [`MdnsLookup`] without a lookup inside and logs a warning instead.
#[derive(Debug)]
struct MdnsLookupBuilder {
    /// Whether to publish this endpoint's addresses as well.
    announce: bool,
}

impl AddressLookupBuilder for MdnsLookupBuilder {
    fn into_address_lookup(
        self,
        endpoint: &Endpoint,
    ) -> Result<impl AddressLookup, AddressLookupBuilderError> {
        let started = MdnsAddressLookup::builder()
            .advertise(self.announce)
            .build(endpoint.id());
        let lookup = match started {
            Ok(lookup) => {
                debug!(announce = self.announce, "mDNS address lookup ready");
                Some(lookup)
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "could not start the mDNS address lookup. Peers on this network are \
                     found only through pkarr and DNS, which need internet access."
                );
                None
            }
        };
        Ok(MdnsLookup(lookup))
    }
}

/// The mDNS address lookup, or nothing if mDNS could not start.
#[derive(Debug)]
struct MdnsLookup(Option<MdnsAddressLookup>);

impl AddressLookup for MdnsLookup {
    fn publish(&self, data: &EndpointData) {
        if let Some(lookup) = &self.0 {
            lookup.publish(&with_loopback(data));
        }
    }

    fn resolve(
        &self,
        endpoint_id: EndpointId,
    ) -> Option<BoxStream<Result<Item, AddressLookupError>>> {
        self.0.as_ref()?.resolve(endpoint_id)
    }
}

/// Returns `data` with a loopback address added for each port it lists.
///
/// mdns-sd announces an address only on the interface whose subnet holds it,
/// and iroh lists no loopback addresses, so without these the loopback
/// interface carries no records. Endpoints on one host then find each other
/// only over the LAN interfaces, which macOS Local Network Privacy closes to
/// processes it has not granted access, such as a launchd agent or a test
/// binary. Loopback stays open to them, and each loopback address reaches the
/// socket iroh bound on the unspecified address with that port.
fn with_loopback(data: &EndpointData) -> EndpointData {
    let loopback: Vec<SocketAddr> = data
        .ip_addrs()
        .map(|addr| {
            let ip: IpAddr = match addr {
                SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
            };
            SocketAddr::new(ip, addr.port())
        })
        .collect();
    let mut data = data.clone();
    data.add_ip_addrs(loopback);
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EndpointConfig;

    /// Binds an endpoint whose only address lookup is mDNS, without an iroh relay.
    async fn bind_mdns_only(announce: bool, alpn: &[u8]) -> Endpoint {
        EndpointConfig::default()
            .with_mdns(Mdns::Off)
            .apply(Builder::empty())
            .clear_address_lookup()
            .address_lookup(MdnsLookupBuilder { announce })
            .relay_mode(iroh::RelayMode::Disabled)
            .alpns(vec![alpn.to_vec()])
            .bind()
            .await
            .expect("binds the endpoint")
    }

    /// A lookup-only endpoint dials an announcing one by its id alone, so the
    /// addresses can only have come from mDNS.
    ///
    /// The two endpoints share a host, so they also find each other over
    /// loopback where LAN multicast is blocked, as for a test binary under
    /// macOS Local Network Privacy.
    #[tokio::test]
    async fn an_announced_endpoint_resolves_over_mdns() {
        const ALPN: &[u8] = b"iroh-live/test/mdns";
        let server = bind_mdns_only(true, ALPN).await;
        let client = bind_mdns_only(false, ALPN).await;

        let accept = async {
            let incoming = server.accept().await.expect("the server endpoint closed");
            incoming.await.expect("accepts the connection").remote_id()
        };
        let connect = async {
            tokio::time::timeout(
                std::time::Duration::from_secs(20),
                client.connect(server.id(), ALPN),
            )
            .await
            .expect("resolves the server over mDNS in time")
            .expect("connects to the server")
        };
        let (remote, conn) = tokio::join!(accept, connect);
        assert_eq!(remote, client.id());
        assert_eq!(conn.remote_id(), server.id());

        conn.close(0u32.into(), b"done");
        client.close().await;
        server.close().await;
    }
}
