//! The rustls crypto provider that iroh and moq share, see [`crypto_provider`].

use std::sync::{Arc, OnceLock};

use iroh::endpoint::{Builder, presets::Preset};
use rustls::{
    Side, SupportedCipherSuite,
    crypto::CryptoProvider,
    quic::{Keys, Version},
};
use tracing::{info, warn};

/// The crypto backends, in the order the selection prefers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Ring,
    AwsLcRs,
    Rind,
}

impl Backend {
    /// Returns the backend the enabled features select.
    ///
    /// ring wins over aws-lc-rs, as in iroh's own presets, so an endpoint
    /// bound with iroh's `presets::N0` runs on the same backend.
    const fn selected() -> Self {
        if cfg!(feature = "crypto-ring") {
            Self::Ring
        } else if cfg!(feature = "crypto-aws-lc-rs") {
            Self::AwsLcRs
        } else {
            Self::Rind
        }
    }

    /// Returns the backend a provider runs on, if it is one of the three.
    ///
    /// Each backend's random source is a unit struct that debug-prints as the
    /// backend's name.
    fn of(provider: &CryptoProvider) -> Option<Self> {
        match format!("{:?}", provider.secure_random).as_str() {
            "Ring" => Some(Self::Ring),
            "AwsLcRs" => Some(Self::AwsLcRs),
            "Rind" => Some(Self::Rind),
            _ => None,
        }
    }

    /// Returns the backend's name, as its feature names it.
    const fn name(self) -> &'static str {
        match self {
            Self::Ring => "ring",
            Self::AwsLcRs => "aws-lc-rs",
            Self::Rind => "rind",
        }
    }

    /// Installs the backend as the process default, unless one is installed.
    ///
    /// Returns whether this call installed it.
    fn install(self) -> bool {
        match self {
            #[cfg(feature = "crypto-ring")]
            Self::Ring => rustls::crypto::ring::default_provider()
                .install_default()
                .is_ok(),
            #[cfg(feature = "crypto-aws-lc-rs")]
            Self::AwsLcRs => rustls::crypto::aws_lc_rs::default_provider()
                .install_default()
                .is_ok(),
            // rind, which moq installs by itself if nothing is installed, with
            // a suite first that iroh's token key can use.
            _ => {
                let mut provider = rind_rustls::default_provider();
                token_key_suite_first(&mut provider);
                provider.install_default().is_ok()
            }
        }
    }
}

/// The key length iroh hands the AEAD that seals its QUIC tokens.
const TOKEN_KEY_LEN: usize = 32;

/// Moves a TLS 1.3 suite with a 32-byte key to the front, unless one is first.
///
/// iroh seals and opens its QUIC Retry and address-validation tokens with the
/// AEAD of the provider's first TLS 1.3 suite, under a 32-byte key. With a
/// shorter key, as AES-128-GCM has, the AEAD panics on the first token an
/// endpoint seals or opens. rind lists AES-128-GCM first on CPUs with AES
/// instructions, ring and aws-lc-rs list AES-256-GCM first. The other suites
/// keep their order, so AES-128-GCM stays for QUIC's Initial packets.
///
/// Returns whether the order changed.
fn token_key_suite_first(provider: &mut CryptoProvider) -> bool {
    let key_len =
        |suite: &SupportedCipherSuite| suite.tls13().map(|tls13| tls13.aead_alg.key_len());
    let first = provider.cipher_suites.iter().find_map(key_len);
    if first.is_none_or(|len| len == TOKEN_KEY_LEN) {
        return false;
    }
    let Some(index) = provider
        .cipher_suites
        .iter()
        .position(|suite| key_len(suite) == Some(TOKEN_KEY_LEN))
    else {
        return false;
    };
    let suite = provider.cipher_suites.remove(index);
    provider.cipher_suites.insert(0, suite);
    true
}

/// Returns whether every QUIC suite of the provider seals packets per path.
///
/// iroh's multipath QUIC seals and opens every packet with
/// `encrypt_in_place_for_path` and `decrypt_in_place_for_path`, which rustls
/// leaves failing by default. rind-rustls up to 0.23.4 keeps that default.
fn seals_per_path(provider: &CryptoProvider) -> bool {
    provider
        .cipher_suites
        .iter()
        .filter_map(|suite| suite.tls13())
        .filter_map(|suite| suite.quic.map(|quic| (suite, quic)))
        .all(|(suite, quic)| {
            let keys = Keys::initial(Version::V1, suite, quic, &[0; 8], Side::Client);
            let mut payload = [0u8; 16];
            keys.local
                .packet
                .encrypt_in_place_for_path(1, 0, &[0], &mut payload)
                .is_ok()
        })
}

/// Returns the rustls crypto provider for iroh's and moq's TLS.
///
/// A cargo feature picks the backend: `crypto-ring`, `crypto-aws-lc-rs`, the
/// default, or `crypto-rind`. Features are additive, so more than one can be
/// on in a build. The first of ring, aws-lc-rs and rind that is on wins, in
/// that order, which is the order iroh's own presets prefer, so `crypto-rind`
/// takes effect only with default features off. rind is also what a build
/// gets with none of them on, since moq compiles it in either way. The
/// default moves to `crypto-rind` once rind-rustls releases per-path QUIC
/// keys (kixel-ai/rind#1278).
///
/// The first call installs the backend as rustls's process default. If the
/// process installed a provider before, that one stays and is returned
/// instead, so an application that installs its own provider first runs
/// iroh-live on it. Every call returns the same `Arc`. Two installs happen
/// without the application asking for them: moq code that runs first, such
/// as a hand-built `moq_tokio::client::Config`, installs rind, and rustls's
/// `ClientConfig::builder()` installs ring when rustls has only its `ring`
/// feature on, as through reqwest's `rustls-tls`. The first call logs a
/// warning when the provider it finds is not the selected backend.
///
/// iroh seals its QUIC tokens with the first TLS 1.3 suite under a 32-byte
/// key, so the provider lists such a suite first: rind's AES-256-GCM goes
/// before its AES-128-GCM. When the provider installed first lists a suite
/// with a shorter key first, as rind's default does on CPUs with AES
/// instructions, this returns a reordered copy instead of the process
/// default, and moq keeps the process default.
///
/// [`MoqPreset`](crate::MoqPreset), [`MinimalPreset`] and
/// [`EndpointConfig`](crate::EndpointConfig) hand it to iroh. moq's QUIC,
/// WebTransport and media relay configs read the process default when they are
/// built, and moq installs rind there if nothing is installed yet. Call this
/// before building a moq config by hand, so the selected backend is
/// installed before moq installs its fallback. Relay links do so before
/// they build a moq client.
///
/// # Panics
///
/// Panics if a QUIC suite of the provider cannot seal packets per path,
/// which iroh's multipath QUIC needs on every packet. rind-rustls 0.23.4 from
/// crates.io cannot; the message names the `[patch.crates-io]` block that
/// fixes it.
///
/// # Examples
///
/// An application that installs its own provider first runs on it:
///
/// ```no_run
/// # #[cfg(feature = "crypto-ring")]
/// # {
/// let _ = rustls::crypto::ring::default_provider().install_default();
/// let provider = iroh_live_node::crypto_provider();
/// assert!(std::sync::Arc::ptr_eq(
///     &provider,
///     rustls::crypto::CryptoProvider::get_default().unwrap()
/// ));
/// # }
/// ```
pub fn crypto_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            let selected = Backend::selected();
            let installed = selected.install();
            let provider = CryptoProvider::get_default()
                .expect("a crypto provider is installed")
                .clone();
            let backend = Backend::of(&provider);
            if installed {
                info!(
                    backend = selected.name(),
                    "installed the rustls crypto provider"
                );
            } else if backend != Some(selected) {
                warn!(
                    selected = selected.name(),
                    installed = backend.map_or("unknown", Backend::name),
                    "another rustls crypto provider was installed first, \
                     iroh and moq run on it instead of the selected backend"
                );
            }
            assert!(
                seals_per_path(&provider),
                "the rustls crypto provider ({}) cannot seal QUIC packets per \
                 path, which iroh needs. rind-rustls gains this in \
                 kixel-ai/rind#1278: copy the [patch.crates-io] block for rind \
                 and rind-rustls from iroh-live's root Cargo.toml into your \
                 workspace, or turn on crypto-ring or crypto-aws-lc-rs",
                backend.map_or("unknown", Backend::name),
            );
            // A provider installed first, such as rind's default that moq
            // installs, may list a suite first that iroh's token key cannot
            // use. rustls keeps the installed one, so iroh gets a copy.
            let mut reordered = CryptoProvider::clone(&provider);
            if token_key_suite_first(&mut reordered) {
                warn!(
                    installed = backend.map_or("unknown", Backend::name),
                    "the installed rustls crypto provider lists a TLS 1.3 suite \
                     with a short key first, iroh runs on a copy that lists one \
                     with a 32-byte key first for its QUIC tokens"
                );
                return Arc::new(reordered);
            }
            provider
        })
        .clone()
}

/// An iroh preset that sets only the crypto provider.
///
/// It stands in for iroh's `presets::Minimal`, which exists only with one of
/// iroh's `tls-*` features and picks its provider by those, not by this
/// crate's. Use it for an endpoint without iroh relays or address lookups, as in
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

    /// The installed provider is the backend the features select.
    #[test]
    fn the_provider_is_the_selected_backend() {
        let provider = crypto_provider();
        assert_eq!(Backend::of(&provider), Some(Backend::selected()));
    }

    /// Every QUIC suite of the provider seals packets per path.
    ///
    /// This fails on rind-rustls 0.23.4 from crates.io, which lacks the
    /// workspace's patch.
    #[test]
    fn the_provider_seals_per_path() {
        assert!(seals_per_path(&crypto_provider()));
    }

    /// Returns the provider's first TLS 1.3 suite, whose AEAD iroh's token
    /// key uses.
    fn first_tls13(provider: &CryptoProvider) -> &'static rustls::Tls13CipherSuite {
        provider
            .cipher_suites
            .iter()
            .find_map(|suite| suite.tls13())
            .expect("a TLS 1.3 suite")
    }

    /// The provider's first TLS 1.3 suite takes the 32-byte key iroh seals
    /// its QUIC tokens with, and AES-128-GCM stays for Initial packets.
    #[test]
    fn the_first_tls13_suite_takes_a_32_byte_key() {
        let provider = crypto_provider();
        assert_eq!(first_tls13(&provider).aead_alg.key_len(), TOKEN_KEY_LEN);
        assert!(
            provider
                .cipher_suites
                .iter()
                .any(|suite| suite.suite() == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256)
        );
    }

    /// rind's AES-first order gains AES-256-GCM in front and keeps every suite.
    #[test]
    fn rind_lists_aes_256_gcm_first() {
        let mut provider = CryptoProvider {
            cipher_suites: rind_rustls::ALL_CIPHER_SUITES.to_vec(),
            ..rind_rustls::default_provider()
        };
        assert_eq!(first_tls13(&provider).aead_alg.key_len(), 16);
        assert!(token_key_suite_first(&mut provider));
        assert_eq!(
            provider.cipher_suites[0],
            rind_rustls::cipher_suite::TLS13_AES_256_GCM_SHA384
        );
        let mut rest = rind_rustls::ALL_CIPHER_SUITES.to_vec();
        rest.retain(|suite| *suite != rind_rustls::cipher_suite::TLS13_AES_256_GCM_SHA384);
        assert_eq!(provider.cipher_suites[1..], rest);
        // A second pass leaves the order as it is.
        assert!(!token_key_suite_first(&mut provider));
    }

    /// An endpoint on the provider seals a QUIC Retry token and opens it when
    /// the client retries.
    #[tokio::test]
    async fn an_endpoint_retries_a_connection() {
        const ALPN: &[u8] = b"iroh-live-node/test/retry";
        let server = iroh::Endpoint::builder(MinimalPreset)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .expect("bind server");
        let client = iroh::Endpoint::bind(MinimalPreset)
            .await
            .expect("bind client");
        let accept = async {
            let incoming = server.accept().await.expect("an incoming connection");
            assert!(!incoming.remote_addr_validated());
            incoming.retry().expect("a Retry");
            let incoming = server.accept().await.expect("the retried connection");
            assert!(incoming.remote_addr_validated());
            incoming.accept().expect("accept").await.expect("handshake")
        };
        let connect = client.connect(server.addr(), ALPN);
        let (accepted, connected) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(accept, connect)
            })
            .await
            .expect("the handshake finishes in time");
        connected.expect("connect");
        drop(accepted);
        tokio::join!(client.close(), server.close());
    }
}
