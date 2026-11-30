//! The rustls crypto provider that iroh and moq share, see [`crypto_provider`].

use std::sync::{Arc, OnceLock};

use iroh::endpoint::{Builder, presets::Preset};
use rustls::crypto::CryptoProvider;
use tracing::{debug, info};

/// The crypto backends, in the order the selection prefers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    AwsLcRs,
    Ring,
    Rind,
}

impl Backend {
    /// Returns the backend the enabled features select.
    const fn selected() -> Self {
        if cfg!(feature = "crypto-aws-lc-rs") {
            Self::AwsLcRs
        } else if cfg!(feature = "crypto-ring") {
            Self::Ring
        } else {
            Self::Rind
        }
    }

    /// Returns the backend's name, as its feature names it.
    const fn name(self) -> &'static str {
        match self {
            Self::AwsLcRs => "aws-lc-rs",
            Self::Ring => "ring",
            Self::Rind => "rind",
        }
    }

    /// Installs the backend as the process default, unless one is installed.
    fn install(self) {
        let installed = match self {
            #[cfg(feature = "crypto-aws-lc-rs")]
            Self::AwsLcRs => rustls::crypto::aws_lc_rs::default_provider()
                .install_default()
                .is_ok(),
            #[cfg(feature = "crypto-ring")]
            Self::Ring => rustls::crypto::ring::default_provider()
                .install_default()
                .is_ok(),
            // moq's own rind provider, which keeps a provider already installed.
            _ => {
                let before = CryptoProvider::get_default().is_some();
                moq_tokio::crypto::install_default();
                !before
            }
        };
        if installed {
            info!(
                backend = self.name(),
                "installed the rustls crypto provider"
            );
        } else {
            debug!(
                backend = self.name(),
                "a rustls crypto provider was installed already, keeping it"
            );
        }
    }
}

/// Returns the rustls crypto provider for iroh's and moq's TLS.
///
/// A cargo feature picks the backend: `crypto-aws-lc-rs`, `crypto-ring`, or
/// `crypto-rind`, the default. Features are additive, so more than one can be
/// on in a build. The first of aws-lc-rs, ring and rind that is on wins, in
/// that order. rind is also what a build gets with none of them on, since moq
/// compiles it in either way.
///
/// The first call installs the backend as rustls's process default. If the
/// process installed a provider before, that one stays and is returned
/// instead, so an application that installs its own provider first runs
/// iroh-live on it. Every call returns the same `Arc`.
///
/// [`MoqPreset`](crate::MoqPreset), [`MinimalPreset`] and
/// [`EndpointConfig`](crate::EndpointConfig) hand it to iroh, and relay links
/// call it before they build a moq client. moq's QUIC, WebTransport and relay
/// configs read the process default when they are built, so iroh and moq
/// share one provider. Call it before building a moq config by hand, such as
/// a `moq_tokio::client::Config`, so that config reads the same provider:
/// moq refuses a dial whose TLS config has another provider than the
/// endpoint it runs on.
///
/// # Panics
///
/// Panics if no provider is installed after the install, which rustls rules
/// out.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            Backend::selected().install();
            CryptoProvider::get_default()
                .expect("a crypto provider is installed")
                .clone()
        })
        .clone()
}

/// An iroh preset that sets only the crypto provider.
///
/// It stands in for iroh's `presets::Minimal`, which exists only with one of
/// iroh's `tls-*` features and picks its provider by those, not by this
/// crate's. Use it for an endpoint without relays or address lookups, as in
/// tests. It sets [`crypto_provider`].
///
/// ```no_run
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let endpoint = iroh::Endpoint::bind(iroh_live_node::MinimalPreset).await?;
/// # drop(endpoint);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct MinimalPreset;

impl Preset for MinimalPreset {
    fn apply(self, builder: Builder) -> Builder {
        builder.crypto_provider(crypto_provider())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_provider_is_the_process_default() {
        let provider = crypto_provider();
        assert!(Arc::ptr_eq(&provider, &crypto_provider()));
        let installed = CryptoProvider::get_default().expect("installed");
        assert!(Arc::ptr_eq(&provider, installed));
        assert!(Arc::ptr_eq(&provider, &moq_tokio::crypto::provider()));
    }

    /// The installed provider is the backend the features select. Each
    /// provider's random source is a unit struct that debug-prints as the
    /// backend's name.
    #[test]
    fn the_provider_is_the_selected_backend() {
        let expected = match Backend::selected() {
            Backend::AwsLcRs => "AwsLcRs",
            Backend::Ring => "Ring",
            Backend::Rind => "Rind",
        };
        let provider = crypto_provider();
        assert_eq!(format!("{:?}", provider.secure_random), expected);
    }
}
