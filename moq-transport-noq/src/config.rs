//! noq client and server configs that offer the MoQ ALPNs.
//!
//! noq negotiates ALPN in its TLS config rather than per dial, so these are
//! where the ALPNs of [`Transport::connect`](crate::Transport::connect) and
//! of an accepting endpoint come from.

use std::sync::Arc;

use n0_error::e;
use noq::crypto::rustls::QuicClientConfig;
#[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
use noq::crypto::rustls::QuicServerConfig;
#[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{
    ClientConfig, ConfigBuilder, RootCertStore, WantsVerifier, client::WantsClientCert,
    crypto::CryptoProvider,
};

use crate::Error;

/// Returns the provider of the backend the features select, ring first, then
/// aws-lc-rs, then rind.
#[cfg(feature = "crypto-ring")]
fn selected() -> Option<CryptoProvider> {
    Some(rustls::crypto::ring::default_provider())
}

#[cfg(all(feature = "crypto-aws-lc-rs", not(feature = "crypto-ring")))]
fn selected() -> Option<CryptoProvider> {
    Some(rustls::crypto::aws_lc_rs::default_provider())
}

#[cfg(all(
    feature = "crypto-rind",
    not(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))
))]
fn selected() -> Option<CryptoProvider> {
    Some(rind_rustls::default_provider())
}

#[cfg(not(any(
    feature = "crypto-rind",
    feature = "crypto-ring",
    feature = "crypto-aws-lc-rs"
)))]
fn selected() -> Option<CryptoProvider> {
    None
}

/// Returns the selected backend's provider, or the one the process installed.
fn provider() -> Result<Arc<CryptoProvider>, Error> {
    selected()
        .map(Arc::new)
        .or_else(|| CryptoProvider::get_default().cloned())
        .ok_or_else(|| e!(Error::NoCryptoProvider))
}

/// Returns `alpns` as rustls takes them.
fn owned(alpns: &[&[u8]]) -> Vec<Vec<u8>> {
    alpns.iter().map(|alpn| alpn.to_vec()).collect()
}

/// Returns a TLS 1.3 client config builder on the selected provider.
fn client_builder() -> Result<ConfigBuilder<ClientConfig, WantsVerifier>, Error> {
    ClientConfig::builder_with_provider(provider()?)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(Error::tls)
}

/// Finishes a client config that offers `alpns`.
fn finish_client(
    builder: ConfigBuilder<ClientConfig, WantsClientCert>,
    alpns: &[&[u8]],
) -> Result<noq::ClientConfig, Error> {
    let mut tls = builder.with_no_client_auth();
    tls.alpn_protocols = owned(alpns);
    let quic = QuicClientConfig::try_from(tls).map_err(Error::tls)?;
    Ok(noq::ClientConfig::new(Arc::new(quic)))
}

/// Returns a noq client config that trusts `roots` and offers
/// [`dial_alpns`](crate::dial_alpns), [`ALPN`](crate::ALPN) first.
///
/// Set it as the endpoint's default client config for
/// [`Transport::connect`](crate::Transport::connect), or pass it to
/// [`Transport::connect_with`](crate::Transport::connect_with). It runs on the
/// backend the `crypto-*` features select, or on the provider the process
/// installed if none is on.
///
/// # Errors
///
/// Fails with [`Error::NoCryptoProvider`] if there is no provider, and with
/// [`Error::Tls`] if the provider cannot run TLS 1.3 or QUIC's initial suite.
pub fn client_config(roots: impl Into<Arc<RootCertStore>>) -> Result<noq::ClientConfig, Error> {
    client_config_with_alpns(roots, &crate::dial_alpns())
}

/// Returns a noq client config that trusts `roots` and offers `alpns`, first
/// choice first.
///
/// For a client that dials only some MoQ versions, such as moq-lite-07
/// alone, which [`client_config`] does not offer. A connection on an ALPN
/// outside [`alpns`](crate::alpns) is refused by
/// [`Transport::new`](crate::Transport::new).
///
/// ```no_run
/// # fn run(roots: noq::rustls::RootCertStore) -> Result<(), moq_transport_noq::Error> {
/// let config = moq_transport_noq::client_config_with_alpns(roots, &[b"moq-lite-07"])?;
/// # drop(config);
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Fails as [`client_config`] does.
pub fn client_config_with_alpns(
    roots: impl Into<Arc<RootCertStore>>,
    alpns: &[&[u8]],
) -> Result<noq::ClientConfig, Error> {
    finish_client(client_builder()?.with_root_certificates(roots), alpns)
}

/// Returns a noq client config that trusts the operating system's roots and
/// offers [`dial_alpns`](crate::dial_alpns), [`ALPN`](crate::ALPN) first.
///
/// For dialing a server whose certificate a public authority issued, such as
/// a MoQ relay on the internet. Runs on the provider
/// [`client_config`] runs on.
///
/// # Errors
///
/// Fails as [`client_config`] does, and with [`Error::Tls`] if the platform
/// verifier cannot load the system's roots.
#[cfg(feature = "platform-verifier")]
pub fn client_config_with_platform_verifier() -> Result<noq::ClientConfig, Error> {
    use rustls_platform_verifier::BuilderVerifierExt;

    let builder = client_builder()?
        .with_platform_verifier()
        .map_err(Error::tls)?;
    finish_client(builder, &crate::dial_alpns())
}

/// Returns a noq server config that presents `cert_chain` and accepts every
/// ALPN in [`alpns`](crate::alpns), newest first.
///
/// `key` is the private key of the chain's first certificate. Pass the config
/// to `noq::Endpoint::server`, and wrap each accepted connection with
/// [`Transport::new`](crate::Transport::new). It needs the ring or aws-lc-rs
/// backend, since noq derives its retry tokens with one of them; on rind
/// alone, build the server config with `noq::ServerConfig::new` and a token
/// key of your own.
///
/// # Errors
///
/// Fails with [`Error::Tls`] if `key` does not fit `cert_chain` or the
/// backend cannot run TLS 1.3 or QUIC's initial suite.
#[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
pub fn server_config(
    cert_chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<noq::ServerConfig, Error> {
    server_config_with_alpns(cert_chain, key, &crate::alpns())
}

/// Returns a noq server config that presents `cert_chain` and accepts
/// `alpns`, first choice first.
///
/// For a server that accepts only some MoQ versions. TLS picks the first of
/// `alpns` that the client offers. Needs ring or aws-lc-rs, as
/// [`server_config`] does.
///
/// # Errors
///
/// Fails as [`server_config`] does.
#[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
pub fn server_config_with_alpns(
    cert_chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    alpns: &[&[u8]],
) -> Result<noq::ServerConfig, Error> {
    let mut tls = rustls::ServerConfig::builder_with_provider(provider()?)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(Error::tls)?
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .map_err(Error::tls)?;
    tls.alpn_protocols = owned(alpns);
    let quic = QuicServerConfig::try_from(tls).map_err(Error::tls)?;
    Ok(noq::ServerConfig::with_crypto(Arc::new(quic)))
}
