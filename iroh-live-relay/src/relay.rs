//! The bound relay: moq-relay for browsers, and the iroh session handler for iroh clients.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{extract::Path, routing::get};
use iroh::{Endpoint, EndpointId, SecretKey, protocol::RouterBuilder};
use iroh_live_node::{EndpointConfig, Mdns};
use moq_relay::cluster::Cluster;
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use rustls::server::ResolvesServerCert;
use tokio_util::sync::DropGuard;
use tracing::{info, warn};

use crate::{
    Access, Browsers, Config, Error, admit, iroh_sessions::IrohSessions, pull, relay_error,
    serve_embedded_file, shared_port,
};

/// A relay with its listeners bound, ready to mount on a router and run.
///
/// [`bind`](Self::bind) binds the browser listeners and reads the access
/// settings. The relay serves iroh clients on the endpoint it was bound with,
/// once [`mount`](Self::mount) adds it to that endpoint's router, and serves
/// browsers once [`run`](Self::run) runs.
///
/// # Examples
///
/// ```no_run
/// # async fn run(config: iroh_live_relay::Config) -> Result<(), iroh_live_relay::Error> {
/// use iroh::protocol::Router;
/// use iroh_live_relay::Relay;
///
/// let endpoint = iroh_live_relay::bind_endpoint().await?;
/// let relay = Relay::bind(config, endpoint.clone()).await?;
/// let router = relay.mount(Router::builder(endpoint)).spawn();
/// let result = relay.run().await;
/// router.shutdown().await.ok();
/// result
/// # }
/// ```
#[derive(derive_more::Debug)]
pub struct Relay {
    #[debug(skip)]
    moq: moq_relay::Relay,
    access: Access,
    sessions: IrohSessions,
    endpoint_id: EndpointId,
    quic_addr: SocketAddr,
    http_addr: Option<SocketAddr>,
    https_addr: Option<SocketAddr>,
    /// Whether [`mount`](Self::mount) was called, so [`run`](Self::run) can warn if not.
    mounted: AtomicBool,
    /// Answers the browser admissions, unless an auth server does.
    #[debug(skip)]
    _admit_task: Option<AbortOnDropHandle<()>>,
    /// Stops the mounted iroh session handler when the relay drops, as [`run`](Self::run) returns or is cancelled.
    #[debug(skip)]
    _stop_sessions: DropGuard,
    /// The domains of the ACME certificate, empty without --tls-acme.
    acme_domains: Vec<String>,
    /// Orders and renews the ACME certificate.
    #[cfg(feature = "acme")]
    _acme: Option<crate::acme::Acme>,
}

impl Relay {
    /// Checks `config`, reads its files, and binds the browser listeners, with `endpoint` for iroh.
    ///
    /// It logs the access summary and its warnings, such as that the relay
    /// is open. With `--tls-acme` it starts ordering the certificate, which
    /// the listeners serve once the CA issued it, and renews it while the
    /// relay lives.
    ///
    /// The relay's id is `endpoint`'s, and it pulls tickets over `endpoint`
    /// too. It runs moq-relay on
    /// [`iroh_live_node::crypto_provider`], the backend the `crypto-*`
    /// features select, or on a provider the process installed before.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] if the access settings contradict
    /// each other, with [`Error::ListenConfig`] if the listener or TLS
    /// settings do, with [`Error::ConfigFile`] if the config names a file that
    /// [`Config::merge_file`] did not merge, with [`Error::NoDataDir`] if
    /// `--tls-acme` has no cache directory, and with [`Error::Relay`] if a
    /// listener does not bind.
    pub async fn bind(config: Config, endpoint: Endpoint) -> Result<Self, Error> {
        iroh_live_node::crypto_provider();
        config.check()?;
        let endpoint_id = endpoint.id();
        let mut access = Access::load(&config, endpoint_id)?;
        access.check_files();
        // Logged here, so an embedded relay states its access too, the
        // warning of an open relay included.
        info!(access = ?access.mode(), summary = %access.summary().join("\n"), "access");
        for warning in access.warnings() {
            warn!("{warning}");
        }

        #[cfg(feature = "acme")]
        let acme = config
            .acme_settings()?
            .map(|settings| crate::acme::Acme::start(&settings))
            .transpose()?;
        #[cfg(feature = "acme")]
        let resolver = acme.as_ref().map(crate::acme::Acme::resolver);
        #[cfg(not(feature = "acme"))]
        let resolver = None;
        let mut moq = moq_relay::Relay::load(moq_config(&config, resolver)?)
            .await
            .map_err(relay_error)?;
        let quic_addr = moq
            .quic_addr()
            .ok_or_else(|| relay_error(anyhow::anyhow!("the QUIC listener is not bound")))?;
        let web_addrs = moq.web_addrs();
        if let Some(https) = web_addrs.https.filter(|_| !config.tls_acme.is_empty())
            && https.port() != 443
        {
            warn!(
                port = https.port(),
                "the ACME CA validates each domain on TCP port 443, and the HTTPS listener is \
                 not on it: forward port 443 to it, or bind it with --https-bind"
            );
        }

        let pulls =
            pull::Pulls::new(endpoint, moq.cluster().clone()).with_limits(config.pull_limits);
        // Without an auth server, `admit` decides every browser session.
        let admissions = moq
            .admissions()
            .filter(|_| !matches!(access.browsers, Browsers::AuthServer));
        let admit_task = match admissions {
            Some(admissions) => Some(AbortOnDropHandle::new(tokio::spawn(admit(
                admissions,
                pulls.clone(),
                access.clone(),
            )))),
            None => {
                info!("the auth server decides browser sessions, which pull no tickets");
                None
            }
        };
        // Not moq-relay's iroh listener: `IrohSessions` accepts iroh clients,
        // since it knows who they are.
        let sessions = IrohSessions::new(moq.cluster().clone(), pulls, access.clone());
        let mut relay = Self {
            moq,
            access,
            _stop_sessions: sessions.stop_on_drop(),
            sessions,
            endpoint_id,
            quic_addr,
            http_addr: web_addrs.http,
            https_addr: web_addrs.https,
            mounted: AtomicBool::new(false),
            _admit_task: admit_task,
            acme_domains: config.tls_acme.clone(),
            #[cfg(feature = "acme")]
            _acme: acme,
        };
        let routes = relay.web_routes();
        relay.moq = relay.moq.with_web(routes);
        Ok(relay)
    }

    /// Returns the endpoint id iroh clients reach the relay at.
    #[must_use]
    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint_id
    }

    /// Returns the relay's access state, which sets the policy for iroh clients.
    ///
    /// A clone outlives [`run`](Self::run), so it can replace the policy or
    /// have the sessions decided again while the relay serves.
    #[must_use]
    pub fn access(&self) -> &Access {
        &self.access
    }

    /// Returns the cluster that every session publishes into and reads from.
    #[must_use]
    pub fn cluster(&self) -> &Cluster {
        self.moq.cluster()
    }

    /// Returns the address of the WebTransport listener.
    #[must_use]
    pub fn quic_addr(&self) -> SocketAddr {
        self.quic_addr
    }

    /// Returns the address of the web viewer's HTTP listener, if it has one.
    ///
    /// A relay with a certificate of its own serves HTTP only with `--http-bind`.
    #[must_use]
    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.http_addr
    }

    /// Returns the address of the web viewer's HTTPS listener, if it has one.
    #[must_use]
    pub fn https_addr(&self) -> Option<SocketAddr> {
        self.https_addr
    }

    /// Returns the domains of the certificate the relay gets over ACME, empty without --tls-acme.
    pub fn acme_domains(&self) -> &[String] {
        &self.acme_domains
    }

    /// Returns the address of moq-relay's internal listener, with `/metrics` and `/sessions`, if it has one.
    #[must_use]
    pub fn internal_addr(&self) -> Option<SocketAddr> {
        self.moq.internal().addr()
    }

    /// Mounts the relay's iroh session handler on `router` under the moq ALPNs.
    ///
    /// `router` must belong to the endpoint the relay was bound with. The
    /// caller may add its own protocols, and spawns and shuts down the router.
    /// The handler serves while the relay lives: once the relay drops, it
    /// closes its sessions and refuses new ones.
    pub fn mount(&self, router: RouterBuilder) -> RouterBuilder {
        if router.endpoint().id() != self.endpoint_id {
            warn!(
                relay = %self.endpoint_id,
                router = %router.endpoint().id(),
                "the relay is mounted on another endpoint than it was bound with: clients dial \
                 the relay's endpoint id, which is the bound endpoint's, so they do not reach \
                 this router"
            );
        }
        self.mounted.store(true, Ordering::Relaxed);
        self.sessions.clone().mount(router)
    }

    /// Returns the relay's HTTP routes: moq-relay's and the web viewer's.
    ///
    /// Add routes to them and pass the result to [`with_web`](Self::with_web).
    /// moq-relay's routes serve `/certificate.sha256` and apply CORS to GETs.
    pub fn web_routes(&self) -> axum::Router {
        self.moq
            .web()
            .routes()
            .route("/", get(|| async { serve_embedded_file("index.html") }))
            .route(
                "/{*path}",
                get(|Path(path): Path<String>| async move { serve_embedded_file(&path) }),
            )
    }

    /// Returns this relay serving `routes` over HTTP, instead of [`web_routes`](Self::web_routes).
    #[must_use]
    pub fn with_web(mut self, routes: axum::Router) -> Self {
        self.moq = self.moq.with_web(routes);
        self
    }

    /// Returns this relay draining on SIGINT and SIGTERM if `signals`, which is the default.
    ///
    /// Without signals, drain it with [`shutdown_trigger`](Self::shutdown_trigger).
    #[must_use]
    pub fn with_signals(mut self, signals: bool) -> Self {
        self.moq = self.moq.with_signals(signals);
        self
    }

    /// Returns a handle that drains the relay, as SIGINT does.
    pub fn shutdown_trigger(&self) -> ShutdownTrigger {
        ShutdownTrigger(self.moq.shutdown_trigger().clone())
    }

    /// Serves browsers until a drain ends, then closes the iroh sessions.
    ///
    /// With signals, the first SIGINT or SIGTERM drains the browser sessions,
    /// and a second one ends the relay at once. Dropping the future stops the
    /// listeners and the accepted connections, and the iroh session handler
    /// as a return does. The router, with the caller's other protocols, stays
    /// the caller's to shut down.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Relay`] if moq-relay fails.
    pub async fn run(self) -> Result<(), Error> {
        if !self.mounted.load(Ordering::Relaxed) {
            warn!("the relay is not mounted on a router, so it refuses every iroh client");
        }
        // The rest of `self` drops on return, or with the future, which
        // stops the iroh session handler.
        self.moq.run().await.map_err(relay_error)
    }
}

/// The certificate the relay's QUIC and HTTPS listeners serve.
enum Certificate {
    /// Self-signed, which the page pins through `/certificate.sha256`.
    Generated,
    /// The --tls-cert and --tls-key files.
    Files { cert: PathBuf, key: PathBuf },
    /// What a resolver picks, such as the ACME certificate.
    Resolver(Arc<dyn ResolvesServerCert>),
}

/// Returns moq-relay's config: the `[moq]` settings, with the listeners, TLS and auth the relay sets.
///
/// `resolver` serves the certificate in place of --tls-cert, and answers
/// the ACME challenge on the HTTPS listener.
pub(crate) fn moq_config(
    config: &Config,
    resolver: Option<Arc<dyn ResolvesServerCert>>,
) -> Result<moq_relay::Config, Error> {
    let mut moq = config.moq.clone();
    // `admit` decides browsers unless an auth server does. The public
    // prefixes stay with `admit`, which applies them to browsers and iroh
    // clients alike.
    moq.auth = moq_relay::auth::Config::default();
    moq.auth.url = config.auth.url.clone();
    moq.file = None;
    moq.handoff = moq_relay::handoff::Config::default();
    // moq-relay admits a LAN peer to every path itself, without asking `admit`.
    moq.cluster.lan = moq_relay::cluster::LanConfig::default();
    // The viewer serves `/` and every other path, which the WebSocket
    // fallback would take.
    moq.web.ws = false;
    let certificate = match (
        resolver,
        config.tls_cert.clone().zip(config.tls_key.clone()),
    ) {
        (Some(resolver), _) => Certificate::Resolver(resolver),
        (None, Some((cert, key))) => Certificate::Files { cert, key },
        (None, None) => Certificate::Generated,
    };
    // The web listener the page comes from shares the QUIC port unless told
    // otherwise. On port 0 moq-relay would draw a separate port for each, and
    // the page, which dials the port it was served from, would find no QUIC
    // listener there.
    let page_bind = match certificate {
        Certificate::Generated => config.http_bind,
        Certificate::Files { .. } | Certificate::Resolver(_) => config.https_bind,
    };
    let quic_bind = match page_bind {
        Some(_) => config.bind,
        None => shared_port(config.bind).map_err(|err| {
            relay_error(anyhow::Error::new(err).context("no port is free for both QUIC and HTTP"))
        })?,
    };
    moq.listen.bind = Some(moq_tokio::listen::Bind::Addr(quic_bind));
    // Plain TCP and Unix sockets would carry sessions, and their tokens, past
    // the listeners the relay reports and warns about.
    moq.listen.tcp = moq_tokio::tcp::Config::default();
    #[cfg(unix)]
    {
        moq.listen.unix = moq_tokio::unix::Config::default();
    }
    match certificate {
        Certificate::Files { cert, key } => {
            // moq-relay reloads both files when they change, for QUIC and HTTPS alike.
            moq.listen.tls.cert = vec![cert.clone()];
            moq.listen.tls.key = vec![key.clone()];
            moq.listen.tls.generate = Vec::new();
            moq.web.https.cert = vec![cert];
            moq.web.https.key = vec![key];
            moq.web.https.listen = Some(page_bind.unwrap_or(quic_bind));
            moq.web.http.listen = config.http_bind;
        }
        Certificate::Resolver(resolver) => {
            moq.listen.tls.cert = Vec::new();
            moq.listen.tls.key = Vec::new();
            moq.listen.tls.generate = Vec::new();
            moq.listen.tls.resolver = Some(resolver.clone());
            moq.web.https.cert = Vec::new();
            moq.web.https.key = Vec::new();
            moq.web.https.resolver = Some(resolver);
            // The ACME CA's TLS-ALPN-01 challenge comes in over TCP, never
            // QUIC, so the HTTPS listener answers it.
            #[cfg(feature = "acme")]
            {
                moq.web.https.handshake_alpn = vec![crate::acme::CHALLENGE_ALPN.to_vec()];
            }
            moq.web.https.listen = Some(page_bind.unwrap_or(quic_bind));
            moq.web.http.listen = config.http_bind;
        }
        Certificate::Generated => {
            // Self-signed: the page pins it through `/certificate.sha256`.
            moq.listen.tls.cert = Vec::new();
            moq.listen.tls.key = Vec::new();
            moq.listen.tls.generate = vec!["localhost".to_string()];
            moq.web.https = moq_relay::web::Https::default();
            moq.web.http.listen = Some(page_bind.unwrap_or(quic_bind));
        }
    }
    Ok(moq)
}

/// A handle that drains a [`Relay`] from another task.
#[derive(Clone, derive_more::Debug)]
#[debug("ShutdownTrigger")]
pub struct ShutdownTrigger(moq_relay::shutdown::Trigger);

impl ShutdownTrigger {
    /// Starts the drain: sessions get a GOAWAY, and [`Relay::run`] returns once they left.
    ///
    /// Calling it again keeps the first drain's deadline.
    pub fn start(&self) {
        self.0.start();
    }
}

/// Binds the relay's default endpoint: the key in the data directory, announced over mDNS.
///
/// The key is in `IROH_LIVE_RELAY_DATA`, or else in `iroh-live-relay/` under
/// the platform's data directory. The relay makes it on the first run.
///
/// # Errors
///
/// Fails with [`Error::Identity`] if the key file cannot be read or written,
/// and with [`Error::Bind`] if the endpoint does not bind.
pub async fn bind_endpoint() -> Result<Endpoint, Error> {
    iroh_live_node::crypto_provider();
    let secret_key = secret_key()?;
    // mDNS finds a ticket's publisher on this machine or LAN at once, where
    // pkarr and DNS take seconds and need internet. `Announce`, since clients
    // reach the relay by endpoint id.
    let endpoint = EndpointConfig::default()
        .with_secret_key(secret_key)
        .with_mdns(Mdns::Announce)
        .bind()
        .await
        .map_err(|source| {
            e!(Error::Bind {
                source: Arc::new(source)
            })
        })?;
    info!(endpoint_id = %endpoint.id(), "iroh endpoint bound");
    Ok(endpoint)
}

/// Loads the relay's iroh identity, generating and storing one on first run.
///
/// Every ticket through this relay names its endpoint id, so a file that does
/// not hold a key is an error, and never a reason to make a new identity.
fn secret_key() -> Result<SecretKey, Error> {
    let dir = data_dir()?;
    let path = dir.join("iroh_secret_key");
    std::fs::create_dir_all(&dir)
        .and_then(|()| iroh_live_node::load_or_create_secret_key(&path))
        .map_err(|source| {
            e!(Error::Identity {
                path,
                source: Arc::new(source)
            })
        })
}

/// Returns the relay's data directory: `IROH_LIVE_RELAY_DATA`, or else `iroh-live-relay/` in the platform's.
pub(crate) fn data_dir() -> Result<PathBuf, Error> {
    match std::env::var_os("IROH_LIVE_RELAY_DATA") {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(dirs::data_dir()
            .ok_or_else(|| e!(Error::NoDataDir))?
            .join("iroh-live-relay")),
    }
}
