//! A media relay that serves iroh-live broadcasts to browsers, native moq clients and iroh nodes.
//!
//! An *identified* client proved its endpoint key in the handshake: an iroh
//! node, over iroh. An *unidentified* client is known only by the bearer
//! token it presents, if any: a browser over WebTransport, or a native moq
//! client such as OBS or the `moq` CLI over QUIC. What each session may
//! read and publish depends on the relay's access mode.
//!
//! A relay needs an access setting to start. Any `--auth-*` or `--rcan-*`
//! flag makes it *private*: a session gets what its token grants, or the
//! `--auth-public-*` prefixes without one. Unidentified clients present
//! bearer tokens (JWTs), and identified clients bearer tokens or key-bound
//! rcan chains. `--auth-open` makes it *open* instead: it verifies no
//! tokens, every session reads every broadcast, an identified client
//! publishes only at its own paths ([`relay_policy`]), and an unidentified
//! one only under `anon/`.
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
//! [`Relay::bind`] binds the listeners of unidentified clients, [`Relay::mount`] adds the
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
//! config.auth.rcan_principals = vec![team];
//! config.auth.public_subscribe = vec!["demo".parse().expect("a prefix")];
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

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use axum::response::IntoResponse;
use clap::{Args, FromArgMatches};
use include_dir::{Dir, include_dir};
use iroh::protocol::Router;
use moq_net::Prefix;
use n0_error::{AnyError, e};
use tracing::warn;

mod access;
mod admission;
mod error;
mod iroh_sessions;
mod paths;
#[cfg(feature = "test-util")]
pub mod pull;
#[cfg(not(feature = "test-util"))]
mod pull;
mod relay;
mod tokens;
mod unidentified;
mod watched;

pub use self::{
    access::{Access, AccessMode},
    error::Error,
    paths::relay_policy,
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
    /// flag only an rcan chain that grants pulling may do that. With it, on a
    /// relay opened with --auth-open anyone may, and on a private one so may a
    /// session without a token whose public prefixes reach the path. Meant
    /// for local and development use.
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
    /// Unidentified clients publish under `anon/`, and identified (iroh)
    /// clients at their own paths. Anyone who reaches the relay reads everything on it, so it suits local
    /// and development use. It contradicts every other access setting.
    #[arg(id = "auth_open", long = "auth-open")]
    pub open: bool,

    /// Verifies JWTs with the keys in this file, and makes the relay private.
    ///
    /// The file holds a JWK or a JWK set, as `moq auth` writes them, and is a
    /// regular file, since the relay reads it again: not a pipe. A JWT is
    /// a bearer token, so prefer --rcan-principal chains for iroh clients.
    /// The relay reads the file again when it changes, and decides every live
    /// session again within a second: a session whose token no longer
    /// verifies ends, whatever its client.
    #[arg(id = "auth_key", long = "auth-key", value_name = "PATH")]
    pub key: Option<PathBuf>,

    /// Asks this auth server about every unidentified client's session, as moq-relay does, and makes the relay private.
    ///
    /// The server decides unidentified clients only, and alone:
    /// --max-token-lifetime, --max-session and the relay's refusal of chains
    /// then hold for identified (iroh) clients only. Those present tokens that --auth-key or --rcan-principal
    /// verify, and are refused without them. The rule that keeps publishing
    /// under `live/` and `rooms/` to own paths holds for identified clients
    /// only too: the server must never grant an unidentified client
    /// publishing there, and the relay warns at startup.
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

    /// Lets sessions without a token publish under these prefixes, and makes the relay private.
    ///
    /// With `--auth-public-subscribe`, it sets the relay's public area. A
    /// prefix covers its path and every path beneath it, and `""` covers
    /// every path. Wildcards are refused. A publish prefix may not reach a
    /// publisher's own paths, see the relay reference.
    #[arg(
        id = "auth_public_publish",
        long = "auth-public-publish",
        value_name = "PREFIX",
        value_delimiter = ','
    )]
    pub public_publish: Vec<Prefix>,

    /// Lets sessions without a token subscribe under these prefixes, and makes the relay private.
    #[arg(
        id = "auth_public_subscribe",
        long = "auth-public-subscribe",
        value_name = "PREFIX",
        value_delimiter = ','
    )]
    pub public_subscribe: Vec<Prefix>,

    /// Accepts rcan capability chains that this key issued, from iroh clients, and makes the relay private.
    ///
    /// `KEY` is the principal's key as `irl key` prints it. Repeatable. A
    /// chain grants the moq path `P` as the resource `moq/P/`: `read`
    /// subscribes, `write` publishes, and `read` with `use` pulls.
    #[arg(id = "rcan_principal", long = "rcan-principal", value_name = "KEY")]
    pub rcan_principals: Vec<iroh::PublicKey>,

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
    /// At this bound the relay sends an identified (iroh) client a GOAWAY, and
    /// the client dials a new session with the same token. An unidentified
    /// client's session closes as expired, and the client dials again.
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
    /// No client: a token grants what it states, cut to own paths under `live/` and `rooms/`.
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
        assert!(config.auth.key.is_none() && config.auth.public_publish.is_empty());
        assert!(!config.auth.open && parse(&["--auth-open"]).unwrap().auth.open);
        let config = parse(&["--auth-key", "keys.jwk"]).expect("a key");
        assert_eq!(
            config.auth.key.as_deref(),
            Some(std::path::Path::new("keys.jwk"))
        );
        let config = parse(&["--auth-public-subscribe", "anon,demo"]).expect("prefixes");
        assert_eq!(config.auth.public_subscribe.len(), 2);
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
