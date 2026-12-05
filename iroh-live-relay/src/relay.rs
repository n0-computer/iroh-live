//! The bound relay: moq-relay for browsers, and the iroh session handler for iroh clients.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::routing::get;
use iroh::{Endpoint, EndpointId, SecretKey, protocol::RouterBuilder};
use iroh_live_node::{EndpointConfig, Mdns};
use moq_relay::cluster::Cluster;
use n0_error::e;
use n0_future::task::AbortOnDropHandle;
use tokio_util::sync::DropGuard;
use tracing::{info, warn};

use crate::{
    Access, Browsers, Config, Error, admit, iroh_sessions::IrohSessions, pull, relay_error,
    serve_viewer, shared_port,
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
    http_addr: SocketAddr,
    /// Whether the HTTP listener serves the WebSocket fallback.
    websocket: bool,
    /// Whether [`mount`](Self::mount) was called, so [`run`](Self::run) can warn if not.
    mounted: AtomicBool,
    /// Answers the browser admissions, unless an auth server does.
    #[debug(skip)]
    _admit_task: Option<AbortOnDropHandle<()>>,
    /// Stops the mounted iroh session handler when the relay drops, as [`run`](Self::run) returns or is cancelled.
    #[debug(skip)]
    _stop_sessions: DropGuard,
}

impl Relay {
    /// Checks `config`, reads its files, and binds the browser listeners, with `endpoint` for iroh.
    ///
    /// It logs the access summary and its warnings, such as that the relay
    /// is open.
    ///
    /// The relay's id is `endpoint`'s. The relay pulls tickets over `endpoint` too. It runs moq-relay on
    /// [`iroh_live_node::crypto_provider`], the backend the `crypto-*`
    /// features select, or on a provider the process installed before.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] if the access settings contradict
    /// each other, and with [`Error::Relay`] if a listener does not bind.
    pub async fn bind(config: Config, endpoint: Endpoint) -> Result<Self, Error> {
        iroh_live_node::crypto_provider();
        let endpoint_id = endpoint.id();
        let mut access = Access::load(&config, endpoint_id)?;
        access.check_files();
        // Logged here, so an embedded relay states its access too, the
        // warning of an open relay included.
        info!(access = ?access.mode(), "{}", access.summary());
        for warning in access.warnings() {
            warn!("{warning}");
        }

        let mut relay_config = moq_relay::Config::default();
        // The public prefixes stay with the relay's own `admit`, which applies
        // them to browsers and iroh clients alike.
        relay_config.auth.url = config.auth.url.clone();
        // HTTP shares the QUIC port unless told otherwise. On port 0 moq-relay
        // would draw a separate port for each, and the page, which dials the
        // port it was served from, would find no QUIC listener there.
        let (quic_bind, http_bind) = match config.http_bind {
            Some(http_bind) => (config.bind, http_bind),
            None => {
                let bind = shared_port(config.bind).map_err(|err| {
                    relay_error(
                        anyhow::Error::new(err).context("no port is free for both QUIC and HTTP"),
                    )
                })?;
                (bind, bind)
            }
        };
        relay_config.listen.bind = Some(moq_tokio::listen::Bind::Addr(quic_bind));
        // Self-signed TLS. No ACME yet.
        relay_config.listen.tls.generate = vec!["localhost".to_string()];
        relay_config.web.http.listen = Some(http_bind);
        let websocket = config.serves_websocket();
        relay_config.web.ws = websocket;
        let mut moq = moq_relay::Relay::load(relay_config)
            .await
            .map_err(relay_error)?;
        let quic_addr = moq
            .quic_addr()
            .ok_or_else(|| relay_error(anyhow::anyhow!("the QUIC listener is not bound")))?;
        let http_addr = moq
            .web_addrs()
            .http
            .ok_or_else(|| relay_error(anyhow::anyhow!("the HTTP listener is not bound")))?;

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
            http_addr,
            websocket,
            mounted: AtomicBool::new(false),
            _admit_task: admit_task,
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

    /// Returns the address of the web viewer's HTTP listener.
    #[must_use]
    pub fn http_addr(&self) -> SocketAddr {
        self.http_addr
    }

    /// Reports whether the HTTP listener serves the WebSocket fallback, as [`Config::serves_websocket`] decides.
    #[must_use]
    pub fn serves_websocket(&self) -> bool {
        self.websocket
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
    ///
    /// The routes cover every path, with the fallback or with a 404 of their
    /// own, so a [`fallback`](axum::Router::fallback) added to them never
    /// runs: add a route for each path to serve.
    /// moq-relay's routes serve `/certificate.sha256`, the WebSocket fallback
    /// on every other path if [`serves_websocket`](Self::serves_websocket),
    /// and apply CORS to GETs. A plain GET or HEAD of `/` or of a file of the
    /// viewer gets the viewer instead.
    pub fn web_routes(&self) -> axum::Router {
        let routes = self.moq.web().routes();
        // A layer wraps only the routes there are, and moq-relay adds its
        // fallback after it. Its WebSocket routes cover `/` and every other
        // path, so without them the viewer needs routes of its own. They
        // answer what the viewer does not serve with a 404.
        let routes = if self.websocket {
            routes
        } else {
            let not_found = get(|| async { axum::http::StatusCode::NOT_FOUND });
            routes
                .route("/", not_found.clone())
                .route("/{*path}", not_found)
        };
        routes.layer(axum::middleware::from_fn(serve_viewer))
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
    let dir = match std::env::var_os("IROH_LIVE_RELAY_DATA") {
        Some(dir) => PathBuf::from(dir),
        None => dirs::data_dir()
            .ok_or_else(|| e!(Error::NoDataDir))?
            .join("iroh-live-relay"),
    };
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
