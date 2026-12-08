//! Relay links by URL: `https://`, `http://`, `moqt://` and `moql://` media
//! relays, through moq-tokio's client.
//!
//! moq-tokio has no iroh transport, so `iroh://` media relays take the
//! parent module's [`iroh_uplink`](super::iroh_uplink) instead. A moq-tokio
//! connection runs moq's connect policy itself.

use std::sync::Arc;

use moq_net::{NodeId, SessionError, auth, origin};
use moq_tokio::connection::Phase;
use n0_error::{AnyError, e};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watchable;
use tracing::{debug, info, warn};
use url::Url;

use super::{RELAY_COST, RelayStatus, Uplink};
use crate::{
    Error, LinkId,
    handshake::node_id,
    link::{self, LatestSample},
    node::Shared,
    state::served,
};

/// Returns whether `url` names a media relay this module dials.
pub(super) fn is_url_relay(url: &Url) -> bool {
    matches!(url.scheme(), "https" | "http" | "moqt" | "moql")
}

/// Builds the uplink to the media relay at `config.url`, the tokens its sessions present, and its hop.
///
/// A moq-tokio connection starts dialing at once and keeps its own tokens
/// across redials. The tokens' handle is the authorization every session of
/// the link shares.
pub(super) fn uplink(
    shared: &Arc<Shared>,
    config: &super::RelayConfig,
    subscriber: Option<origin::Producer>,
) -> Result<(Uplink, auth::Tokens, NodeId), Error> {
    // A relay that declares a hop of its own is matched by kind instead.
    let hop = node_id(&iroh::SecretKey::generate().public());
    // The client's TLS config reads the process default, and moq installs
    // rind there if nothing is installed. Install the selected backend first,
    // for a node whose endpoint was not bound through `MoqPreset`.
    crate::crypto_provider();
    // The same versions as an iroh dial, see `moq_transport_iroh::ALPN`.
    let mut tokio_config = moq_tokio::client::Config::default();
    tokio_config.connect.version = moq_transport_iroh::dial_versions();
    let mut client = tokio_config
        .init()
        .map_err(|err| {
            e!(Error::Relay {
                source: Arc::new(AnyError::from_std(err))
            })
        })?
        .with_publisher(served(&shared.table))
        .with_peer_node(hop)
        .with_cost(RELAY_COST)
        .with_credentials(config.tokens.clone());
    if let Some(subscriber) = subscriber {
        client = client.with_subscriber(subscriber);
    }
    let connection = client.connect(config.url.clone());
    let tokens = connection.tokens();
    Ok((Uplink::Tokio(Box::new(connection)), tokens, hop))
}

/// Runs a moq-tokio relay link until its client gives up.
pub(super) async fn tokio_uplink(
    shared: Arc<Shared>,
    connection: moq_tokio::Connecting,
    link: LinkId,
    latest_sample: LatestSample,
    status: Watchable<RelayStatus>,
) {
    let monitor = link::monitor_relay(connection.monitor(), latest_sample);
    let watch = connection.monitor();
    // Aborts the connection for every clone when the task ends, so a
    // `RelayLink` handle held past shutdown does not keep redialing.
    let _stop = StopOnDrop(connection);
    let _monitor = AbortOnDropHandle::new(tokio::spawn(monitor));
    let mut seen = watch.state();
    loop {
        match &seen.phase {
            Phase::Connected { .. } | Phase::Migrating { .. } => {
                if status.set(RelayStatus::Connected).is_ok() {
                    info!("relay connected");
                }
            }
            Phase::Disconnected { failure, .. } => {
                if status.set(RelayStatus::Reconnecting).is_ok() {
                    warn!(error = ?failure, "relay session dropped, redialing");
                }
            }
            Phase::Connecting { failure, .. } => debug!(error = ?failure, "relay connecting"),
            // A link that gave up, such as on a refused token, is worth a
            // warning. One stopped locally is not.
            Phase::Closed {
                failure: Some(failure),
                ..
            } => {
                warn!(error = ?failure, "relay link closed for good");
                break;
            }
            Phase::Closed { failure: None, .. } => {
                debug!("relay link closed");
                break;
            }
            phase => debug!(?phase, "relay link phase"),
        }
        let update = tokio::select! {
            // The connection aborts as the task ends.
            _ = shared.shutdown.cancelled() => break,
            update = watch.state_changed(seen.revision) => update,
        };
        match update {
            Ok(observation) => seen = observation,
            // A detach aborts the connection, which is no failure.
            Err(moq_tokio::Error::Stopped) => {
                debug!("relay link stopped");
                break;
            }
            Err(err) => {
                warn!(error = %err, "relay link ended");
                break;
            }
        }
    }
    status.set(RelayStatus::Detached).ok();
    shared.state.lock().expect("poisoned").remove_link(link);
}

/// Waits until a moq-tokio connection's loop has stopped.
///
/// A stopped monitor means the loop is gone as well.
pub(super) async fn closed(monitor: &moq_tokio::connection::Monitor) {
    let mut state = monitor.state();
    while !matches!(state.phase, Phase::Closed { .. }) {
        match monitor.state_changed(state.revision).await {
            Ok(next) => state = next,
            Err(_) => break,
        }
    }
}

/// A guard that aborts a moq-tokio connection when dropped.
struct StopOnDrop(moq_tokio::Connecting);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.abort(SessionError::Cancel.into());
    }
}
