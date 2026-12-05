//! A media relay that serves iroh-live broadcasts to browsers.
//!
//! Browsers connect over WebTransport, iroh clients over iroh. What each
//! session may read and publish depends on the relay's access mode.
//!
//! A relay needs an access setting to start. Any `--auth-*` or `--rcan-*`
//! flag makes it *private*: a session gets what its token grants, or the
//! `--auth-public-*` prefixes without one. Browsers present JWTs, and iroh
//! clients JWTs or rcan chains. `--auth-open` makes it *open* instead: it
//! verifies no tokens, every session reads every broadcast, an iroh client
//! publishes only at its own paths ([`relay_policy`]), and a browser only
//! under `anon/`.
//!
//! A session that names a broadcast ticket may have the relay pull it from
//! its publisher, within the [`PullLimits`]. The media relay reference in the
//! iroh-live docs lists the access and pull rules.
//!
//! # Examples
//!
//! The relay binary is [`run`] behind a command line, which another CLI gets
//! by flattening [`Config`] into its arguments:
//!
//! ```no_run
//! use clap::Parser;
//!
//! #[derive(Parser)]
//! struct Cli {
//!     #[command(flatten)]
//!     relay: iroh_live_relay::Config,
//! }
//!
//! # async fn main_() -> Result<(), iroh_live_relay::Error> {
//! iroh_live_relay::run(Cli::parse().relay).await
//! # }
//! ```
//!
//! An application that embeds the relay owns the endpoint and its router.
//! [`Relay::bind`] binds the browser listeners, [`Relay::mount`] adds the
//! relay to the router next to the application's own protocols, and
//! [`Relay::run`] serves. This relay admits only the iroh clients in a
//! contact list, under its own rules, and serves one more HTTP route:
//!
//! ```no_run
//! # use iroh::{endpoint::Connection, protocol::{AcceptError, ProtocolHandler}};
//! # #[derive(Debug, Clone)]
//! # struct Echo;
//! # impl ProtocolHandler for Echo {
//! #     async fn accept(&self, _connection: Connection) -> Result<(), AcceptError> {
//! #         Ok(())
//! #     }
//! # }
//! # async fn main_(team: iroh::PublicKey) -> Result<(), iroh_live_relay::Error> {
//! use std::{
//!     collections::BTreeSet,
//!     sync::{Arc, RwLock},
//! };
//!
//! use iroh::{EndpointId, protocol::Router};
//! use iroh_live_node::policy::Policy;
//! use iroh_live_relay::{Config, Relay};
//!
//! let mut config = Config::default();
//! config.auth.rcan.principals = vec![team];
//! config.auth.public.subscribe = vec!["demo".parse().expect("a prefix")];
//! let endpoint = iroh_live_relay::bind_endpoint().await?;
//! let relay = Relay::bind(config, endpoint.clone()).await?;
//!
//! let contacts = Arc::new(RwLock::new(BTreeSet::<EndpointId>::new()));
//! let allowed = contacts.clone();
//! let access = relay.access().clone();
//! access.set_iroh_policy(
//!     access
//!         .default_iroh_policy()
//!         .filter(move |request| allowed.read().expect("poisoned").contains(request.peer())),
//! )?;
//!
//! let routes = relay
//!     .web_routes()
//!     .route("/hello", axum::routing::get(|| async { "hello" }));
//! let relay = relay.with_web(routes);
//! let router = relay
//!     .mount(Router::builder(endpoint))
//!     .accept(b"example/echo/0".to_vec(), Echo)
//!     .spawn();
//! let serving = tokio::spawn(relay.run());
//!
//! // The contacts changed: the relay closes the sessions the filter now refuses.
//! contacts.write().expect("poisoned").clear();
//! access.reauthorize_all();
//!
//! serving.await.expect("the relay task")?;
//! router.shutdown().await.ok();
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

use axum::response::IntoResponse;
use clap::{Args, FromArgMatches};
use include_dir::{Dir, include_dir};
use iroh::protocol::Router;
use moq_auth::lease;
use moq_ext_access::policy::Chain;
use moq_net::Prefix;
use moq_relay::auth::Admissions;
use n0_error::{AnyError, e};
use n0_future::task::{AbortOnDropHandle, JoinSet};
use tracing::{debug, info, warn};

mod access;
mod error;
mod iroh_sessions;
#[cfg(feature = "test-util")]
pub mod pull;
#[cfg(not(feature = "test-util"))]
mod pull;
mod relay;
mod tokens;
mod watched;

use self::{
    access::Browsers,
    iroh_sessions::{browser_grant, requested_ticket},
};
pub use self::{
    access::{Access, AccessMode},
    error::Error,
    iroh_sessions::relay_policy,
    pull::Limits as PullLimits,
    relay::{Relay, ShutdownTrigger, bind_endpoint},
};

/// The bundled web viewer, embedded at build time.
static WEB_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web/dist");

/// Configuration for the media relay server, as clap arguments.
///
/// A relay needs an access setting: `--auth-open`, or any other `--auth-*`
/// or `--rcan-*` flag, which makes it private, see the crate docs. Start
/// from [`Config::default`], which holds the command line's defaults, to
/// build one in code, and set an access setting on it.
#[derive(Args, Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    /// Bind address for WebTransport over QUIC.
    #[arg(long, default_value = "[::]:4443")]
    pub bind: SocketAddr,

    /// Bind address for the web viewer over HTTP.
    ///
    /// Defaults to the --bind address, over TCP.
    #[arg(long)]
    pub http_bind: Option<SocketAddr>,

    /// Who may connect, and with which tokens.
    #[command(flatten)]
    pub auth: AuthConfig,

    /// Lets every session the relay admits to read a ticket's path pull it.
    ///
    /// A pull makes the relay dial an endpoint the client chose. Without this
    /// flag only an rcan chain that grants pulling may do that. With it, on an
    /// relay opened with --auth-open anyone may. Meant for local and development use.
    #[arg(long)]
    pub open_pulls: bool,

    /// When to serve the WebSocket fallback, for browsers without WebTransport.
    ///
    /// The fallback runs on the plain HTTP port, so a `ws://` session sends a
    /// browser's token, and its media, in clear. `auto` serves it on an open
    /// relay, and on a private one if its HTTP listener is on loopback, as
    /// behind a TLS proxy on the same machine, which browsers reach over
    /// `wss://`, or if it has a public area to read. Except with `on`, the
    /// relay refuses a token on a WebSocket session from another machine.
    #[arg(long, value_enum, value_name = "WHEN", default_value_t)]
    pub websocket: WebSocketFallback,

    /// Bounds the pulls the media relay holds and starts.
    #[arg(skip)]
    pub pull_limits: PullLimits,
}

/// The relay's auth settings: the `--auth-*`, `--rcan-*` and token flags.
#[derive(Args, Debug, Clone)]
#[non_exhaustive]
pub struct AuthConfig {
    /// Opens the relay: every session reads every broadcast, and no token is verified.
    ///
    /// Browsers publish under `anon/`, and iroh clients at their own paths.
    /// Anyone who reaches the relay reads everything on it, so it suits local
    /// and development use. It contradicts every other access setting.
    #[arg(id = "auth_open", long = "auth-open")]
    pub open: bool,

    /// Verifies JWTs with the keys in this file, and makes the relay private.
    ///
    /// The file holds a JWK or a JWK set, as `moq auth` writes them. A JWT is
    /// a bearer token, so prefer --rcan-principal chains for iroh clients.
    /// The relay reads the file again when it changes: live iroh sessions see
    /// the change within a second, browser sessions when their token or
    /// --max-session expires.
    #[arg(id = "auth_key", long = "auth-key", value_name = "PATH")]
    pub key: Option<PathBuf>,

    /// Asks this auth server about every browser session, as moq-relay does, and makes the relay private.
    ///
    /// The server decides browsers only, and alone: --max-token-lifetime,
    /// --max-session and the relay's refusals of chains and of tokens in a
    /// ticket's path then hold for iroh clients only. iroh clients present
    /// tokens that --auth-key or --rcan-principal verify, and are refused
    /// without them.
    #[arg(
        id = "auth_url",
        long = "auth-url",
        value_name = "URL",
        conflicts_with_all = ["auth_public_publish", "auth_public_subscribe"]
    )]
    pub url: Option<url::Url>,

    /// Lets iroh clients also publish at their own paths, `live/<id>/...` and `rooms/<id>/...`.
    ///
    /// Any value but `none` makes the relay private.
    #[arg(
        id = "auth_own_paths",
        long = "auth-own-paths",
        value_name = "WHO",
        value_enum,
        default_value_t
    )]
    pub own_paths: OwnPaths,

    /// What sessions without a token may do.
    #[command(flatten)]
    pub public: PublicArea,

    /// The rcan capability chains the relay accepts.
    #[command(flatten)]
    pub rcan: RcanConfig,

    /// Refuses tokens that stay valid for longer than this, JWTs and rcan chains alike.
    ///
    /// Measured from when the token is presented. It bounds a leaked token,
    /// since the relay can revoke a JWT only by its key. `never` also accepts
    /// tokens that never expire, which leaves --max-session as the only bound.
    /// In code, `never` is [`Duration::MAX`].
    #[arg(long, value_name = "DURATION", default_value = "30d", value_parser = parse_lifetime)]
    pub max_token_lifetime: Duration,

    /// Bounds how long a session admitted with a token lasts.
    ///
    /// At this bound the relay sends an iroh client a GOAWAY, and the client
    /// dials a new session with the same token. A browser's session closes as
    /// expired, and the viewer dials again.
    #[arg(long, value_name = "DURATION", default_value = "24h", value_parser = humantime::parse_duration)]
    pub max_session: Duration,
}

/// Which iroh clients also publish at their own paths, as `--auth-own-paths` takes it.
///
/// Their own paths are `live/<id>/...` and `rooms/<id>/...`, which name the
/// client's endpoint id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
#[non_exhaustive]
pub enum OwnPaths {
    /// No client: a token grants exactly what it states.
    #[default]
    None,
    /// Every client, with a token or without. Anyone can make a new endpoint id, so anyone may publish.
    Everyone,
}

/// When the relay serves moq-relay's WebSocket fallback, as `--websocket` takes it.
///
/// The fallback carries a session over TCP on the HTTP port, for browsers
/// without WebTransport and networks that block UDP. That port speaks plain
/// HTTP, so unless a TLS proxy fronts it the session is `ws://`, and a
/// browser's token and media cross the network in clear. The relay refuses
/// a token on a WebSocket session whose peer is not on loopback, unless
/// [`On`](Self::On), so a token is never accepted in clear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
#[non_exhaustive]
pub enum WebSocketFallback {
    /// On an open relay, and on a private one whose HTTP listener is on loopback or that has a public area.
    #[default]
    Auto,
    /// Always, and with tokens from any peer, for a TLS proxy on another machine: without one, tokens go in clear.
    On,
    /// Never: browsers without WebTransport cannot connect.
    Off,
}

/// What sessions without a token may do: the `--auth-public-*` flags.
///
/// Any of them makes the relay private. A prefix covers its path and every
/// path beneath it, and `""` covers every path. Wildcards are refused. A
/// publish prefix may not reach `live/<id>/...` or `rooms/<id>/...`, whose
/// paths name an iroh publisher.
#[derive(Args, Debug, Clone)]
#[non_exhaustive]
pub struct PublicArea {
    /// Lets sessions without a token publish under these prefixes, and makes the relay private.
    #[arg(
        id = "auth_public_publish",
        long = "auth-public-publish",
        value_name = "PREFIX",
        value_delimiter = ','
    )]
    pub publish: Vec<Prefix>,

    /// Lets sessions without a token subscribe under these prefixes, and makes the relay private.
    #[arg(
        id = "auth_public_subscribe",
        long = "auth-public-subscribe",
        value_name = "PREFIX",
        value_delimiter = ','
    )]
    pub subscribe: Vec<Prefix>,
}

/// The rcan capability chains the relay accepts: the `--rcan-*` flags.
#[derive(Args, Debug, Clone)]
#[non_exhaustive]
pub struct RcanConfig {
    /// Accepts rcan capability chains that this key issued, from iroh clients, and makes the relay private.
    ///
    /// `KEY` is the principal's key as `irl key` prints it. Repeatable. A
    /// chain grants the moq path `P` as the resource `moq/P/`: `read`
    /// subscribes, `write` publishes, and `read` with `use` pulls.
    #[arg(id = "rcan_principal", long = "rcan-principal", value_name = "KEY")]
    pub principals: Vec<iroh::PublicKey>,
}

/// Returns the settings of an empty command line.
fn from_empty_command_line<T: Args + FromArgMatches>() -> T {
    let command = T::augment_args(clap::Command::new("relay"));
    let matches = command
        .try_get_matches_from(["relay"])
        .expect("the defaults parse");
    T::from_arg_matches(&matches).expect("the defaults parse")
}

impl Default for Config {
    /// Returns the config of an empty command line, on port 4443 and without an access setting.
    fn default() -> Self {
        from_empty_command_line()
    }
}

impl Default for AuthConfig {
    /// Returns the settings of an empty command line, which set no access.
    fn default() -> Self {
        from_empty_command_line()
    }
}

impl Default for PublicArea {
    /// Returns an empty public area.
    fn default() -> Self {
        from_empty_command_line()
    }
}

impl Default for RcanConfig {
    /// Returns a config that accepts no chains.
    fn default() -> Self {
        from_empty_command_line()
    }
}

/// Parses a duration such as `7d`, or `never` for [`Duration::MAX`].
fn parse_lifetime(text: &str) -> Result<Duration, humantime::DurationError> {
    match text {
        "never" => Ok(Duration::MAX),
        text => humantime::parse_duration(text),
    }
}

/// Runs a relay with `config` on the [default endpoint](bind_endpoint), as the CLI does.
///
/// It is [`Relay::bind`], [`Relay::mount`] on a router of its own, and
/// [`Relay::run`], with signals. It prints the relay's endpoint id, its
/// access and the addresses it listens at to stdout, for an operator and for
/// the browser tests.
///
/// # Errors
///
/// Fails with [`Error::AccessConfig`] if the access settings are missing or
/// contradict each other, before it binds anything, and as [`bind_endpoint`] and
/// [`Relay::bind`] do.
pub async fn run(config: Config) -> Result<(), Error> {
    config.validate()?;
    let endpoint = bind_endpoint().await?;
    let relay = Relay::bind(config, endpoint.clone()).await?;
    print_startup(&relay);
    let router = relay.mount(Router::builder(endpoint)).spawn();
    let result = relay.run().await;
    if let Err(err) = router.shutdown().await {
        warn!(error = %err, "the iroh router did not shut down cleanly");
    }
    result
}

/// Prints the relay's endpoint id, access and listeners to stdout.
fn print_startup(relay: &Relay) {
    let access = relay.access();
    println!("iroh endpoint: {}", relay.endpoint_id());
    // `Relay::bind` logs these, for embedded relays too.
    println!("{}", access.summary());
    for warning in access.warnings() {
        println!("warning: {warning}");
    }
    let quic_port = relay.quic_addr().port();
    let http_port = relay.http_addr().port();
    // The e2e test fixtures parse this line.
    println!("http port: {http_port}");
    // Plain `http`: the page pins the QUIC certificate's fingerprint from
    // `/certificate.sha256`, so the browser never prompts.
    println!("iroh-live relay listening at http://localhost:{http_port}");
    if quic_port == http_port {
        println!("  WebTransport on UDP {quic_port}; the page above connects to it for you");
    } else {
        println!("  WebTransport on UDP {quic_port}, web viewer on TCP {http_port}");
    }
    if relay.serves_websocket() {
        println!("  browsers without WebTransport fall back to WebSocket on TCP {http_port}");
    } else {
        println!("  no WebSocket fallback, so browsers need WebTransport; see --websocket");
    }
}

/// Returns `bind` with a port that is free over both UDP and TCP, when `bind` asks for any port.
///
/// The probe sockets close before moq-relay binds the port, so another
/// process can take it in between, and the media relay then fails to start rather
/// than serve QUIC and HTTP on different ports.
pub(crate) fn shared_port(bind: SocketAddr) -> std::io::Result<SocketAddr> {
    if bind.port() != 0 {
        return Ok(bind);
    }
    let mut last_err = None;
    for _ in 0..16 {
        let udp = std::net::UdpSocket::bind(bind)?;
        let addr = udp.local_addr()?;
        match std::net::TcpListener::bind(addr) {
            Ok(_) => return Ok(addr),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::ErrorKind::AddrInUse.into()))
}

/// Wraps an error of moq-relay, which reports anyhow errors.
pub(crate) fn relay_error(err: anyhow::Error) -> Error {
    e!(Error::Relay {
        source: Arc::new(AnyError::from_anyhow(err)),
    })
}

/// Answers the media relay's admissions until the media relay drops its auth.
///
/// `access` decides each session: on an open relay every session gets
/// [`browser_grant`], and on a private one moq-auth's reference policy
/// decides with the relay's keys and public prefixes. The same admissions
/// cover WebTransport sessions and moq-relay's HTTP routes, `/announced` and
/// `/fetch`, so both get the same rules.
///
/// A session whose path names a ticket reads the ticket's broadcast at that
/// name, and is decided at the broadcast's path, so its token must reach that
/// path. It holds a pull of the broadcast while it runs, if
/// [`Access::start_pull`] lets it. A session that reads the ticket's path but
/// may not pull reads what the publisher pushed there.
///
/// Each grant is held on a lease, so a session's token is verified again
/// when the key file changes, and its grant revoked once the keys no longer
/// verify it. A token a session presents in band later is bounded by
/// `--max-session` from the session's first admission, so renewing it never
/// extends the session.
pub(crate) async fn admit(mut admissions: Admissions, pulls: pull::Pulls, access: Access) {
    // Yields the id of a session that ended, or `None` for an attached credential.
    let mut held = JoinSet::new();
    // When each live session was first admitted, by its id.
    let mut started: HashMap<String, SystemTime> = HashMap::new();
    loop {
        let admission = tokio::select! {
            admission = admissions.next() => match admission {
                Some(admission) => admission,
                None => break,
            },
            Some(ended) = held.join_next(), if !held.is_empty() => {
                if let Ok(Some(id)) = ended {
                    started.remove(&id);
                }
                continue;
            }
        };
        let attached = admission.attached();
        let id = admission.request.id.clone();
        let start = match started.get(&id) {
            Some(start) if attached => *start,
            _ => {
                if attached {
                    debug!(
                        "an attached admission for a session not admitted here, bounding it from now"
                    );
                }
                SystemTime::now()
            }
        };
        // Marked seen before the decision, so a key change during it is not
        // missed.
        let mut changes = access.changes();
        changes.mark_unchanged();
        let forbidden = |reason: String| moq_relay::auth::Error::Forbidden(reason);
        let requested = match requested_ticket(&admission.request.path) {
            Ok(requested) => requested,
            Err(err) => {
                info!(error = %err, "refusing a browser session");
                admission.refuse(forbidden(err.to_string()));
                continue;
            }
        };
        // A ticket's session reads the ticket's broadcast at its root, so it
        // is decided where that broadcast lives.
        let decided_at = requested
            .as_ref()
            .map(|(_, ticket)| format!("/{}", ticket.path()));
        let decided =
            browser_session_grant(&admission, &access, decided_at.as_deref(), start).await;
        let (mut grant, presented) = match decided {
            Ok(decided) => decided,
            Err(err) => {
                info!(path = %admission.request.path, error = %err, "refusing a browser session");
                admission.refuse(err);
                continue;
            }
        };
        let mut pull = None;
        if let Some((name, ticket)) = requested {
            // Whether the session may read the ticket's broadcast, which is the
            // grant's root since it was decided at the broadcast's path.
            let reads_ticket = grant.subscribe.path.matches("");
            // The session's root is the ticket it dialed, so this mounts the
            // broadcast at that name.
            grant
                .mounts
                .insert(String::new(), ticket.path().to_string());
            debug!(path = %admission.request.path, "admitting a ticket's session");
            // An attached admission verifies a token for a session already
            // held, which holds the pull already.
            if !attached {
                let client = pull::Client::from_addr(admission.request.remote);
                // No pull request: a browser presents a JWT at most, which never pulls.
                match access
                    .start_pull(&pulls, client, &name, &ticket, reads_ticket, None)
                    .await
                {
                    Ok(guard) => pull = guard.map(|guard| hold_pull(guard, name)),
                    Err(err) => {
                        info!(path = %admission.request.path, error = %err, "refusing a browser session's pull");
                        admission.refuse(forbidden(err.to_string()));
                        continue;
                    }
                }
            }
        } else {
            debug!(path = %admission.request.path, attached, "admitting a session");
        }
        // The lease ends with the session, and the pull's claim with it.
        let (lease, consumer) = lease::Producer::new(grant);
        admission.grant(consumer);
        if !attached {
            started.insert(id.clone(), start);
        }
        let access = access.clone();
        held.spawn(async move {
            let _pull = pull;
            hold_lease(lease, presented, &access, changes).await;
            (!attached).then_some(id)
        });
    }
}

/// A token a browser session presented, and the path it was verified at.
struct Presented {
    token: String,
    path: String,
}

/// Holds a browser session's `lease` until the session ends.
///
/// When the key file changes, the token the session `presented` is verified
/// again with the keys last read, and the lease revoked once no key verifies
/// it: a removed key file, or a key rotated away.
async fn hold_lease(
    lease: lease::Producer,
    presented: Option<Presented>,
    access: &Access,
    mut changes: tokio::sync::watch::Receiver<u64>,
) {
    let Some(presented) = presented else {
        lease.closed().await;
        return;
    };
    let mut watching = true;
    loop {
        let changed = tokio::select! {
            _ = lease.closed() => return,
            changed = changes.changed(), if watching => changed,
        };
        if changed.is_err() {
            watching = false;
            continue;
        }
        // Without a key file no token was verified here to begin with.
        let verifies = access.key_file().is_none_or(|keys| {
            keys.get()
                .as_ref()
                .as_ref()
                .is_some_and(|keys| keys.verify_grant(&presented.token, &presented.path).is_ok())
        });
        if !verifies {
            info!(path = %presented.path, "the relay's keys no longer verify a browser session's token, revoking it");
            lease.revoke(lease::Reason::Refused);
            return;
        }
    }
}

/// Returns the grant of a browser session, as `access` decides it, and the token it verified.
///
/// The session is decided at `path` if set, else at the path it dialed. An
/// attached admission is decided on the credential it presented in band. A
/// grant for a token ends `--max-session` after `start`, when the session
/// was first admitted.
async fn browser_session_grant(
    admission: &moq_relay::auth::Admission,
    access: &Access,
    path: Option<&str>,
    start: SystemTime,
) -> Result<(moq_auth::Grant, Option<Presented>), moq_relay::auth::Error> {
    let request = &admission.request;
    let forbidden = |reason: String| moq_relay::auth::Error::Forbidden(reason);
    let reference = match &access.browsers {
        Browsers::Reference(reference) => reference,
        Browsers::Open => {
            return browser_grant(path.unwrap_or(&request.path))
                .map(|grant| (grant, None))
                .map_err(|err| forbidden(err.to_string()));
        }
        // moq-relay asks the auth server itself, and the relay never runs
        // `admit` then. A session that gets here anyway is refused, never
        // given the open grant.
        Browsers::AuthServer => {
            return Err(forbidden(
                "the auth server decides browser sessions, not the relay".to_owned(),
            ));
        }
    };
    let request = decided_request(request, admission.attached(), path).map_err(forbidden)?;
    let token = presented_token(&request).map_err(forbidden)?;
    if token.is_some() {
        check_cleartext_token(&request, access.cleartext_tokens).map_err(forbidden)?;
    }
    let mut grant = match reference.decide(&request).await {
        Ok(grant) => grant,
        // The policy holds no keys, so it refuses a JWT it found well-formed
        // and alone as `NoKeys`. The relay verifies it with its own key file,
        // so browsers and iroh clients see the same keys at the same moment.
        // TODO(upstream): give the policy the parsed keys as
        // `serve::Keys::Loaded` once moq-auth has it, and drop this arm.
        Err(moq_auth::serve::Denial::NoKeys) => {
            let token = token
                .as_deref()
                .ok_or_else(|| forbidden("no keys to verify the token".to_owned()))?;
            access
                .key_file()
                .ok_or_else(|| forbidden("this relay verifies no JWTs".to_owned()))?
                .for_new_tokens()
                .map_err(|reason| forbidden(reason.to_owned()))?
                .verify_grant(token, &request.path)
                .map_err(|err| forbidden(format!("invalid token: {err}")))?
        }
        Err(denial) => return Err(forbidden(denial.to_string())),
    };
    let Some(token) = token else {
        return Ok((grant, None));
    };
    let expires = grant.expires.map(SystemTime::from);
    tokens::check_token_expiry(expires, access.max_token_lifetime).map_err(forbidden)?;
    let (end, _) = access.session_end(expires, start);
    grant.expires = end
        .map(TryInto::try_into)
        .transpose()
        .map_err(|_| forbidden("the session's expiry is out of range".to_owned()))?;
    Ok((
        grant,
        Some(Presented {
            token,
            path: request.path,
        }),
    ))
}

/// Returns the request the reference policy decides a browser session on, at `path` if set.
///
/// An `attached` admission verifies a credential for a session already held.
/// moq-relay then leaves the connection's query as dialed, which may still
/// hold the first token, and puts the new one in `token`. The query is
/// dropped, so the policy sees the new token alone rather than two.
///
/// # Errors
///
/// Fails for an attached admission without a token, which the policy would
/// otherwise decide as anonymous.
fn decided_request(
    request: &moq_auth::Request,
    attached: bool,
    path: Option<&str>,
) -> Result<moq_auth::Request, String> {
    let mut request = request.clone();
    if let Some(path) = path {
        path.clone_into(&mut request.path);
    }
    if attached {
        if request.token.is_none() {
            return Err("an attached admission presents no token".to_owned());
        }
        request.query = None;
    }
    Ok(request)
}

/// Refuses a token that a WebSocket session from another machine presents, unless `anywhere`.
///
/// The HTTP port speaks plain HTTP, so such a session's `ws://` URL or SETUP
/// carried the token across the network in clear. A TLS proxy on the same
/// machine reaches the relay from loopback, so its `wss://` sessions pass.
/// `--websocket on` sets `anywhere`, for a TLS proxy on another machine.
///
/// # Errors
///
/// Fails for a WebSocket session whose peer is not on loopback, or unknown.
fn check_cleartext_token(request: &moq_auth::Request, anywhere: bool) -> Result<(), String> {
    let local = request
        .remote
        .is_some_and(|remote| access::is_loopback(remote.ip()));
    if request.transport != moq_auth::Transport::WebSocket || anywhere || local {
        return Ok(());
    }
    Err(
        "a token over ws:// from another machine crossed the network in clear; \
         open the page over https"
            .to_owned(),
    )
}

/// Returns the token a browser session presents: in its SETUP, else as `?jwt=` in its URL.
///
/// # Errors
///
/// Fails for an rcan chain, which a browser cannot hold: it has no key the
/// chain could be bound to.
fn presented_token(request: &moq_auth::Request) -> Result<Option<String>, String> {
    let token = match &request.token {
        Some(token) => String::from_utf8(token.value.clone()).ok(),
        None => request.query.as_deref().and_then(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(key, value)| key == "jwt" && !value.is_empty())
                .map(|(_, value)| value.into_owned())
        }),
    };
    if token.as_deref().is_some_and(Chain::is_chain) {
        return Err("rcan chains are for iroh clients; a browser presents a JWT".to_owned());
    }
    Ok(token)
}

/// Holds `pull` alongside the session that asked for `name`, and logs a failed dial.
///
/// Runs alongside the session, so a session that names an unreachable ticket
/// still starts. Dropping the handle releases the session's hold on the pull.
pub(crate) fn hold_pull(
    pull: pull::PullGuard,
    name: String,
) -> AbortOnDropHandle<Option<pull::PullGuard>> {
    AbortOnDropHandle::new(tokio::spawn(async move {
        match pull.connected().await {
            Ok(()) => Some(pull),
            Err(err) => {
                warn!(%name, error = format_args!("{err:#}"), "pull failed for the ticket in the URL");
                None
            }
        }
    }))
}

/// Serves the embedded web viewer to a plain GET or HEAD of `/` or of one of its files.
///
/// Every other request, a WebSocket upgrade included, goes on to moq-relay's
/// routes, whose catch-all serves the WebSocket fallback on any path. A file
/// says to send no `Referer`, so a token in the query of an old `?jwt=` link
/// does not leave with the page's requests.
pub(crate) async fn serve_viewer(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Only a WebSocket upgrade goes on: a browser ignores another, such as
    // `h2c`, and loads the page.
    let upgrade = request
        .headers()
        .get(axum::http::header::UPGRADE)
        .is_some_and(|upgrade| upgrade.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let method = request.method();
    let reads = method == axum::http::Method::GET || method == axum::http::Method::HEAD;
    // One leading slash, so `//index.html` is no file of the viewer.
    let path = match request.uri().path().strip_prefix('/') {
        Some("") => Some("index.html"),
        Some(path) if !path.starts_with('/') => Some(path),
        _ => None,
    };
    let file = path.and_then(|path| Some((path, WEB_DIR.get_file(path)?)));
    if reads
        && !upgrade
        && let Some((path, file)) = file
    {
        return (
            axum::http::StatusCode::OK,
            [
                (axum::http::header::CONTENT_TYPE, mime_from_path(path)),
                (axum::http::header::REFERRER_POLICY, "no-referrer"),
            ],
            file.contents(),
        )
            .into_response();
    }
    next.run(request).await
}

/// Returns the content type for a file name, from its extension.
fn mime_from_path(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        relay: Config,
    }

    fn parse(args: &[&str]) -> Result<Config, clap::Error> {
        Cli::try_parse_from(std::iter::once("relay").chain(args.iter().copied()))
            .map(|cli| cli.relay)
    }

    /// Any port resolves to one that UDP and TCP can both bind, and a fixed port stays.
    #[test]
    fn any_port_resolves_to_one_free_for_quic_and_http() {
        let bind = shared_port("127.0.0.1:0".parse().unwrap()).expect("a free port");
        assert_ne!(bind.port(), 0);
        let _udp = std::net::UdpSocket::bind(bind).expect("UDP binds the port");
        let _tcp = std::net::TcpListener::bind(bind).expect("TCP binds the port");
        let fixed: SocketAddr = "127.0.0.1:4443".parse().unwrap();
        assert_eq!(shared_port(fixed).unwrap(), fixed);
    }

    #[test]
    fn the_auth_flags_parse() {
        Cli::command().debug_assert();
        let config = parse(&[]).expect("no flags");
        assert!(config.auth.key.is_none() && config.auth.public.publish.is_empty());
        assert!(!config.auth.open && parse(&["--auth-open"]).unwrap().auth.open);
        let config = parse(&["--auth-key", "keys.jwk"]).expect("a key");
        assert_eq!(
            config.auth.key.as_deref(),
            Some(std::path::Path::new("keys.jwk"))
        );
        let config = parse(&["--auth-public-subscribe", "anon,demo"]).expect("prefixes");
        assert_eq!(config.auth.public.subscribe.len(), 2);
        let config = parse(&["--auth-own-paths", "everyone"]).expect("a value");
        assert_eq!(config.auth.own_paths, OwnPaths::Everyone);
        let config = parse(&["--max-token-lifetime", "never"]).expect("never");
        assert_eq!(config.auth.max_token_lifetime, Duration::MAX);
        let config = parse(&["--max-session", "90m"]).expect("a duration");
        assert_eq!(config.auth.max_session, Duration::from_secs(90 * 60));
        assert_eq!(
            parse(&[]).unwrap().auth.max_session,
            Duration::from_secs(24 * 3600)
        );
    }

    /// A renewal on a session dialed with `?jwt=` is decided on the new token alone.
    #[tokio::test]
    async fn an_attached_admission_is_decided_on_its_token_alone() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("key.jwk");
        let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key");
        key.to_file(&path).expect("writes the key");
        let mut reference = moq_auth::serve::Policy::default();
        reference.keys = Some(moq_auth::serve::Keys::File(path));
        let signed = |hours: u64| {
            let mut claims = moq_auth::Claims::default()
                .with_subscribe(["".parse::<moq_auth::Prefix>().expect("a prefix")]);
            claims.expires = Some(
                (SystemTime::now() + Duration::from_secs(hours * 3600))
                    .try_into()
                    .expect("after 1970"),
            );
            key.sign(&claims).expect("signed")
        };
        let mut connection = moq_auth::Request::new("relay", moq_auth::Transport::Quic, "/");
        connection.query = Some(format!("jwt={}", signed(1)));
        let mut renewal = connection.clone();
        renewal.token = Some(moq_auth::Token {
            kind: moq_auth::Token::OUT_OF_BAND,
            value: signed(2).into_bytes(),
        });
        let dialed = decided_request(&connection, false, None).expect("a request");
        reference.decide(&dialed).await.expect("the dialed token");
        let renewed = decided_request(&renewal, true, None).expect("a request");
        reference.decide(&renewed).await.expect("the renewal alone");
        // Without dropping the query, the policy sees two tokens.
        reference.decide(&renewal).await.expect_err("two tokens");
        let mut bare = connection.clone();
        bare.query = None;
        decided_request(&bare, true, None).expect_err("an attachment without a token");
    }

    /// A browser's chain is refused by name, in its URL and in its SETUP alike.
    #[test]
    fn a_browser_presenting_a_chain_is_refused() {
        let chain = format!("{}abc", moq_ext_access::token::RCAN_CHAIN_PREFIX);
        let mut in_url = moq_auth::Request::new("relay", moq_auth::Transport::Quic, "/");
        in_url.query = Some(format!("jwt={chain}"));
        let mut in_setup = moq_auth::Request::new("relay", moq_auth::Transport::Quic, "/");
        in_setup.token = Some(moq_auth::Token {
            kind: moq_auth::Token::OUT_OF_BAND,
            value: chain.into_bytes(),
        });
        for request in [in_url, in_setup] {
            let err = presented_token(&request).expect_err("a chain");
            assert!(err.contains("rcan chains are for iroh clients"), "{err}");
        }
        let mut jwt = moq_auth::Request::new("relay", moq_auth::Transport::Quic, "/");
        jwt.query = Some("jwt=a.b.c".to_owned());
        assert_eq!(presented_token(&jwt).unwrap().as_deref(), Some("a.b.c"));
    }

    /// A token on a WebSocket session from another machine crossed the network in clear, so it is refused unless `--websocket on` takes it.
    #[test]
    fn a_websocket_token_from_another_machine_is_refused() {
        let session = |transport, remote: &str| {
            let mut request = moq_auth::Request::new("relay", transport, "/demo");
            request.remote = Some(remote.parse().expect("an address"));
            request
        };
        let ws = moq_auth::Transport::WebSocket;
        let quic = moq_auth::Transport::Quic;
        for remote in ["127.0.0.1:5000", "[::1]:5000", "[::ffff:127.0.0.1]:5000"] {
            check_cleartext_token(&session(ws, remote), false).expect(remote);
        }
        for remote in [
            "192.168.1.10:5000",
            "[fd00::1]:5000",
            "[::ffff:192.168.1.10]:5000",
        ] {
            let err = check_cleartext_token(&session(ws, remote), false).expect_err(remote);
            assert!(err.contains("in clear"), "{err}");
            check_cleartext_token(&session(ws, remote), true).expect("--websocket on");
            check_cleartext_token(&session(quic, remote), false).expect("WebTransport");
        }
        let mut unknown = session(ws, "127.0.0.1:5000");
        unknown.remote = None;
        check_cleartext_token(&unknown, false).expect_err("no peer address");
    }

    #[test]
    fn the_default_config_is_the_empty_command_line() {
        let config = Config::default();
        assert_eq!(config.bind, "[::]:4443".parse().unwrap());
        assert!(config.auth.key.is_none() && config.auth.own_paths == OwnPaths::None);
        assert_eq!(
            config.auth.max_session,
            parse(&[]).unwrap().auth.max_session
        );
    }

    #[test]
    fn a_key_and_another_auth_source_combine_but_a_url_and_prefixes_conflict() {
        parse(&["--auth-key", "k", "--auth-url", "https://auth.example"]).expect("key and url");
        parse(&["--auth-key", "k", "--auth-public-subscribe", "anon"]).expect("key and prefixes");
        assert!(
            parse(&[
                "--auth-url",
                "https://auth.example",
                "--auth-public-subscribe",
                "anon"
            ])
            .is_err()
        );
    }
}
