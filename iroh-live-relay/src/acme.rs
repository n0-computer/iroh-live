//! Certificates from an ACME CA, such as Let's Encrypt, for the relay's QUIC and HTTPS listeners.

use std::sync::Arc;

use n0_error::e;
use n0_future::{StreamExt, task::AbortOnDropHandle};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
    server::ResolvesServerCert,
};
use tokio_rustls_acme::{
    AcmeConfig, EventOk,
    acme::{LETS_ENCRYPT_PRODUCTION_DIRECTORY, LETS_ENCRYPT_STAGING_DIRECTORY},
    caches::DirCache,
};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{AcmeDirectory, AcmeSettings, Error};

#[cfg(not(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")))]
compile_error!(
    "the `acme` feature needs `crypto-ring` or `crypto-aws-lc-rs`: ACME signs its requests \
     with ring or aws-lc-rs"
);

/// The ALPN of the TLS-ALPN-01 challenge (RFC 8737), which the HTTPS listener answers.
pub(crate) const CHALLENGE_ALPN: &[u8] = tokio_rustls_acme::acme::ACME_TLS_ALPN_NAME;

/// Orders and renews the certificate, and serves it once it is there.
#[derive(derive_more::Debug)]
pub(crate) struct Acme {
    /// Serves the current certificate, and the challenge certificate to the CA.
    #[debug(skip)]
    resolver: Arc<dyn ResolvesServerCert>,
    /// Drives the ACME state machine: the first order, and each renewal.
    #[debug(skip)]
    _task: AbortOnDropHandle<()>,
}

impl Acme {
    /// Starts ordering a certificate for `settings`, or loads the cached one.
    ///
    /// Until a certificate is there, the resolver has none, and handshakes
    /// other than the CA's challenge fail.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidConfig`] if `--tls-acme-ca` cannot be read.
    pub(crate) fn start(settings: &AcmeSettings) -> Result<Self, Error> {
        let provider = iroh_live_node::crypto_provider();
        let config = match &settings.ca {
            None => AcmeConfig::new_with_crypto_provider(&settings.domains, provider),
            Some(path) => {
                let client = ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|err| listen_error(format!("the crypto provider: {err}")))?
                    .with_root_certificates(read_roots(path)?)
                    .with_no_client_auth();
                AcmeConfig::new_with_client_tls_config(&settings.domains, Arc::new(client))
            }
        };
        let directory = match &settings.directory {
            AcmeDirectory::LetsEncrypt => LETS_ENCRYPT_PRODUCTION_DIRECTORY,
            AcmeDirectory::LetsEncryptStaging => LETS_ENCRYPT_STAGING_DIRECTORY,
            AcmeDirectory::Url(url) => url.as_str(),
        };
        let mut state = config
            .contact(
                settings
                    .contact
                    .iter()
                    .map(|email| format!("mailto:{email}")),
            )
            .directory(directory)
            .cache(DirCache::new(settings.cache.clone()))
            .state();
        let resolver: Arc<dyn ResolvesServerCert> = state.resolver();
        info!(
            domains = ?settings.domains,
            directory,
            cache = %settings.cache.display(),
            "getting the TLS certificate over ACME"
        );
        let task = tokio::spawn(
            async move {
                while let Some(event) = state.next().await {
                    match event {
                        Ok(EventOk::DeployedCachedCert) => {
                            info!("serving the cached certificate");
                        }
                        Ok(EventOk::DeployedNewCert) => info!("serving a new certificate"),
                        Ok(event) => debug!(?event, "ACME"),
                        // The state machine retries an order with a backoff.
                        Err(err) => warn!(error = %err, "ACME order failed, retrying"),
                    }
                }
                warn!("the ACME state machine stopped, so the certificate is not renewed");
            }
            .instrument(info_span!("acme")),
        );
        Ok(Self {
            resolver,
            _task: AbortOnDropHandle::new(task),
        })
    }

    /// Returns the resolver that serves the certificate to the QUIC and HTTPS listeners.
    pub(crate) fn resolver(&self) -> Arc<dyn ResolvesServerCert> {
        self.resolver.clone()
    }
}

/// Reads the CA certificates of `--tls-acme-ca`.
fn read_roots(path: &std::path::Path) -> Result<RootCertStore, Error> {
    let read_error = |err: &dyn std::fmt::Display| {
        listen_error(format!("--tls-acme-ca {}: {err}", path.display()))
    };
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(path).map_err(|err| read_error(&err))? {
        let cert = cert.map_err(|err| read_error(&err))?;
        roots.add(cert).map_err(|err| read_error(&err))?;
    }
    if roots.is_empty() {
        return Err(read_error(&"holds no certificate"));
    }
    Ok(roots)
}

fn listen_error(message: String) -> Error {
    e!(Error::InvalidConfig { message })
}
