//! Binding an endpoint: [`MoqPreset`] plus a secret key and mDNS.

use std::{
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
};

use iroh::{
    Endpoint, EndpointId, SecretKey,
    address_lookup::{
        AddressLookup, AddressLookupBuilder, AddressLookupBuilderError,
        Error as AddressLookupError, Item,
    },
    endpoint::Builder,
    endpoint_info::EndpointData,
};
use iroh_mdns_sd::MdnsAddressLookup;
use n0_error::{e, stack_error};
use n0_future::boxed::BoxStream;
use tracing::{debug, info, warn};

use crate::MoqPreset;

/// An error from [`EndpointConfig::from_env`] or [`EndpointConfig::bind`].
#[stack_error(derive, add_meta)]
pub enum EndpointError {
    /// `IROH_SECRET` does not hold a secret key.
    #[error("IROH_SECRET does not hold a secret key")]
    SecretKey { source: iroh::KeyParsingError },
    /// The endpoint's sockets could not be bound.
    #[error("failed to bind the endpoint")]
    Bind { source: iroh::endpoint::BindError },
}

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

/// An endpoint with [`MoqPreset`], a key and mDNS.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct EndpointConfig {
    /// The endpoint's identity. `None` generates an ephemeral one.
    pub secret_key: Option<SecretKey>,
    /// How the endpoint uses mDNS.
    pub mdns: Mdns,
}

impl EndpointConfig {
    /// Returns this config with `secret_key` as the endpoint's identity.
    #[must_use]
    pub fn with_secret_key(mut self, secret_key: SecretKey) -> Self {
        self.secret_key = Some(secret_key);
        self
    }

    /// Returns this config with `mdns` as how the endpoint uses mDNS.
    #[must_use]
    pub fn with_mdns(mut self, mdns: Mdns) -> Self {
        self.mdns = mdns;
        self
    }

    /// Returns the default config with the secret key in `IROH_SECRET`, if set.
    ///
    /// Set `IROH_SECRET` to keep one endpoint id, and so the same tickets,
    /// across restarts.
    ///
    /// # Errors
    ///
    /// Fails with [`EndpointError::SecretKey`] if `IROH_SECRET` is set to
    /// something that is not a secret key.
    pub fn from_env() -> Result<Self, EndpointError> {
        let secret_key = std::env::var_os("IROH_SECRET")
            .map(|key| key.to_string_lossy().parse())
            .transpose()
            .map_err(|source| e!(EndpointError::SecretKey { source }))?;
        Ok(Self {
            secret_key,
            ..Self::default()
        })
    }

    /// Applies this config to `builder` and returns it.
    ///
    /// This sets [`MoqPreset`], the key and mDNS, for a caller that builds
    /// its own endpoint. The preset sets the iroh relay mode, the address lookups
    /// and the QUIC transport config with BBR3, so make your own settings
    /// after this call, not before. For another congestion controller, set
    /// `transport_config(Congestion::Cubic.transport_config())` afterwards
    /// (see [`Congestion`](crate::Congestion)).
    ///
    /// The mDNS lookup starts when the endpoint binds. If it cannot start, as
    /// in a sandbox or on a phone without a multicast lock, the endpoint logs a
    /// warning and goes without it.
    ///
    /// ```no_run
    /// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// use iroh::{RelayMode, endpoint::Builder};
    /// use iroh_live_node::EndpointConfig;
    ///
    /// let endpoint = EndpointConfig::from_env()?
    ///     .apply(Builder::empty())
    ///     .relay_mode(RelayMode::Disabled)
    ///     .bind()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn apply(self, builder: Builder) -> Builder {
        let mut builder = builder.preset(MoqPreset);
        if let Some(key) = self.secret_key {
            builder = builder.secret_key(key);
        }
        let announce = match self.mdns {
            Mdns::Announce => true,
            Mdns::Lookup => false,
            Mdns::Off => return builder,
        };
        builder.address_lookup(MdnsLookupBuilder { announce })
    }

    /// Binds an endpoint with [`MoqPreset`] and this config.
    ///
    /// The endpoint accepts no ALPN until a router mounts handlers on it. The
    /// caller owns it: close it, or shut down the router built on it, which
    /// closes it.
    ///
    /// # Errors
    ///
    /// Fails with [`EndpointError::Bind`] if the endpoint's sockets cannot be
    /// bound.
    pub async fn bind(self) -> Result<Endpoint, EndpointError> {
        let endpoint = self
            .apply(Builder::empty())
            .bind()
            .await
            .map_err(|source| e!(EndpointError::Bind { source }))?;
        info!(id = %endpoint.id(), "endpoint bound");
        Ok(endpoint)
    }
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

/// Loads the secret key stored at `path`, or generates one and stores it there.
///
/// The file holds the key's 32 bytes and is created readable by this user
/// only.
///
/// # Errors
///
/// Fails if the file cannot be read or written, or holds something other than
/// a key.
pub fn load_or_create_secret_key(path: &Path) -> std::io::Result<SecretKey> {
    match std::fs::read(path) {
        Ok(stored) => {
            let bytes = <[u8; 32]>::try_from(stored.as_slice()).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{} does not hold a secret key", path.display()),
                )
            })?;
            Ok(SecretKey::from_bytes(&bytes))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let key = SecretKey::generate();
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options.open(path)?.write_all(&key.to_bytes())?;
            info!(path = %path.display(), id = %key.public(), "stored a new secret key");
            Ok(key)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns a path in the temp dir that nothing else uses.
    fn scratch() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("iroh-live-key-{}", SecretKey::generate().public()))
    }

    #[test]
    fn a_stored_key_reads_back() {
        let path = scratch();
        let created = load_or_create_secret_key(&path).expect("creates the key");
        let loaded = load_or_create_secret_key(&path).expect("loads the key");
        std::fs::remove_file(&path).expect("removes the scratch file");
        assert_eq!(created.to_bytes(), loaded.to_bytes());
    }

    #[test]
    fn a_file_that_is_not_a_key_is_refused() {
        let path = scratch();
        std::fs::write(&path, b"nowhere near a key").expect("writes the scratch file");
        let result = load_or_create_secret_key(&path);
        std::fs::remove_file(&path).expect("removes the scratch file");
        assert!(result.is_err());
    }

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
