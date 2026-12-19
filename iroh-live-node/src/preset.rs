//! The endpoint preset for MoQ and its congestion controllers.
//!
//! [`MoqPreset`] is iroh's N0 preset with this crate's crypto provider and a
//! QUIC transport tuned for MoQ.
//! [`Congestion`] names the controllers to choose from.

use std::{fmt, str::FromStr, sync::Arc};

#[cfg(not(target_family = "wasm"))]
use iroh::address_lookup::DnsAddressLookup;
use iroh::{
    address_lookup::{PkarrPublisher, PkarrResolver},
    endpoint::{Builder, QuicTransportConfig, VarInt, default_relay_mode, presets},
};
use n0_error::stack_error;
use noq_proto::congestion::{Bbr3Config, ControllerFactory, CubicConfig, NewRenoConfig};

/// The prefix of the qlog file names [`Congestion::transport_config`] writes.
#[cfg(feature = "qlog")]
const QLOG_PREFIX: &str = "iroh-live";

/// The QUIC receive window of a connection under [`Congestion::transport_config`], in bytes.
///
/// It bounds what a peer can make the endpoint buffer across all the streams
/// of an open connection before the application reads them, as while a
/// session waits for admission. noq leaves it unbounded, so its 100
/// bidirectional and 100 unidirectional streams at 1.25 MB each allowed
/// 250 MB. A connection the endpoint closed keeps its unread data until QUIC
/// drains it, up to a minute later. Without loss, 16 MiB carries 1.3 Gbit/s
/// at a 100 ms RTT and 540 Mbit/s at 250 ms, room for ten 4K streams, and
/// moq-net reads an admitted session's streams as their data arrives.
const RECEIVE_WINDOW: u32 = 16 << 20;

/// iroh's N0 preset with BBR3 congestion control.
///
/// It sets what iroh's `presets::N0` sets: n0's pkarr publisher and resolver,
/// its DNS address lookup and the default iroh relays. The crypto provider is
/// [`crypto_provider`](crate::crypto_provider), the backend this crate's
/// features select, where iroh's preset would pick one by iroh's own `tls-*`
/// features.
///
/// Works anywhere iroh takes a preset:
///
/// ```no_run
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let endpoint = iroh::Endpoint::bind(iroh_live_node::MoqPreset).await?;
/// # Ok(())
/// # }
/// ```
///
/// moq-net sends every subscriber the publisher's send-rate estimate,
/// `cwnd / rtt`. A live publisher sends less than the link could take, and
/// under CUBIC, iroh's default, its window grows until something is lost, so
/// the estimate shows room to spare on a full link. BBR3 sizes the window from
/// the delivery rate it measures, so the estimate tracks the link. The
/// transport config also bounds a connection's receive window at 16 MiB, see
/// [`Congestion::transport_config`].
///
/// With the `qlog` feature, the endpoint writes a qlog trace of each
/// connection into `QLOGDIR`, see [`Congestion::transport_config`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MoqPreset;

impl presets::Preset for MoqPreset {
    fn apply(self, builder: Builder) -> Builder {
        let mut builder = crate::MinimalPreset
            .apply(builder)
            .address_lookup(PkarrPublisher::n0_dns())
            .address_lookup(PkarrResolver::n0_dns());
        #[cfg(not(target_family = "wasm"))]
        {
            builder = builder.address_lookup(DnsAddressLookup::n0_dns());
        }
        builder
            .relay_mode(default_relay_mode())
            .transport_config(Congestion::default().transport_config())
    }
}

/// A QUIC congestion controller.
///
/// [`MoqPreset`] binds an endpoint with [`Bbr3`](Self::Bbr3), which keeps
/// moq-net's send-rate estimate on the link. The others are there to compare
/// against. An endpoint uses one controller for every connection, and
/// one dial can take another by setting
/// [`transport_config`](Self::transport_config) in
/// [`ConnectOpts::with_quic`](crate::ConnectOpts::with_quic).
///
/// It parses from its name in any case, and displays as that name.
///
/// ```
/// use iroh_live_node::Congestion;
///
/// let congestion: Congestion = "cubic".parse().expect("a known controller");
/// assert_eq!(congestion, Congestion::Cubic);
/// assert_eq!(congestion.to_string(), "CUBIC");
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Congestion {
    /// BBR3, which paces to the delivery rate it measures.
    #[default]
    Bbr3,
    /// CUBIC, iroh's own default, which grows its window until a packet is lost.
    Cubic,
    /// NewReno, the classic loss-based controller.
    NewReno,
}

impl Congestion {
    /// Every controller, BBR3 first.
    pub const ALL: [Self; 3] = [Self::Bbr3, Self::Cubic, Self::NewReno];

    /// Returns the name it displays as and parses from.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Bbr3 => "BBR3",
            Self::Cubic => "CUBIC",
            Self::NewReno => "NewReno",
        }
    }

    /// Returns a QUIC transport config with this controller, a 16 MiB receive window, and iroh's other defaults.
    ///
    /// Pass it to an endpoint builder's `transport_config`, or to one dial in
    /// `iroh::endpoint::ConnectOptions`. The receive window bounds what a peer
    /// makes the endpoint buffer on one connection before the application
    /// reads it, which iroh's defaults leave at 250 MB.
    ///
    /// With the `qlog` feature, the config writes a qlog trace of every
    /// connection into the directory the `QLOGDIR` environment variable names.
    /// This call reads `QLOGDIR` and creates the directory, so setting it
    /// afterwards has no effect, and without it nothing is written.
    ///
    /// Each side writes one file per connection, named
    /// `iroh-live-<unix ms>-<connection id>-<client|server>.qlog`. The
    /// connection id is the client's first destination id, so both ends of a
    /// connection name their file with the same id.
    ///
    /// The traces log every packet, so a file grows about as large as the
    /// data its connection sends, and nothing rotates or caps them. They
    /// also hold the peers' IP addresses. `QLOGDIR` is a shared name that
    /// quiche, ngtcp2 and curl read too, so set it only while you diagnose.
    #[must_use]
    pub fn transport_config(self) -> QuicTransportConfig {
        let builder = QuicTransportConfig::builder()
            .congestion_controller_factory(self.factory())
            .receive_window(VarInt::from_u32(RECEIVE_WINDOW));
        #[cfg(feature = "qlog")]
        let builder = builder.qlog_from_env(QLOG_PREFIX);
        builder.build()
    }

    /// Returns the factory that builds this controller for each path.
    fn factory(self) -> Arc<dyn ControllerFactory + Send + Sync + 'static> {
        match self {
            Self::Bbr3 => Arc::new(Bbr3Config::default()),
            Self::Cubic => Arc::new(CubicConfig::default()),
            Self::NewReno => Arc::new(NewRenoConfig::default()),
        }
    }
}

impl fmt::Display for Congestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Congestion {
    type Err = UnknownCongestion;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|congestion| congestion.name().eq_ignore_ascii_case(name))
            .ok_or_else(|| UnknownCongestion(name.to_string()))
    }
}

/// An error returned when a name is not that of a [`Congestion`] controller.
#[stack_error(derive)]
#[derive(Clone, PartialEq, Eq)]
#[error("unknown congestion controller {_0:?}: expected BBR3, CUBIC, or NewReno (any case)")]
pub struct UnknownCongestion(String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_controller_parses_from_its_name() {
        for congestion in Congestion::ALL {
            assert_eq!(congestion.to_string().parse(), Ok(congestion));
            assert_eq!(congestion.name().to_lowercase().parse(), Ok(congestion));
        }
        assert!("vegas".parse::<Congestion>().is_err());
    }
}
