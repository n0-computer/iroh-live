//! A media relay that serves iroh-live broadcasts to browsers, native moq clients and iroh nodes.
//!
//! An *identified* client is an iroh node that proved its endpoint key in the
//! handshake. An *unidentified* client, a browser over WebTransport or a
//! native moq client over QUIC, is known only by the bearer token it
//! presents, if any.
//!
//! A relay needs an access setting to start. Any `--auth-*` or `--rcan-*`
//! flag but `--auth-open-pulls`, which grants no reading, makes it *private*: a session gets what its token grants, or the
//! `--auth-public-*` prefixes without one. Unidentified clients present
//! bearer tokens (JWTs); identified clients present bearer tokens or
//! key-bound rcan chains. `--auth-open` makes it *open*: no tokens are
//! verified, every session reads everything, identified clients publish only
//! at their spots in `live` and unidentified ones only under `anon/`.
//!
//! The relay declares [peer areas](iroh_live_node::PeerAreas): `live/{peer}`,
//! `rooms/{group}/{peer}` and those `--peer-area` adds. Inside a peer area an
//! identified client publishes only at its *spot*, the prefix that names its
//! endpoint id, such as `live/<id>/...` or `rooms/<room id>/<id>/...`, and only
//! where its grant reaches. An unidentified client has no spot, so it
//! publishes in no peer area. A grant that publishes above a peer area, such
//! as one for every path or for `rooms`, is refused for every client. So an
//! iroh-live node can trust the relay with `live` and with a room, see
//! [`MediaRelayConfig::with_trusted_prefix`](iroh_live_node::MediaRelayConfig::with_trusted_prefix).
//!
//! A session that names a broadcast ticket may have the relay pull it from
//! its publisher, within the [`PullLimits`].
//!
//! # Examples
//!
//! The relay binary is [`run`] behind a command line; another CLI can flatten
//! [`Config`] into its arguments:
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
//! This one admits only the iroh clients in a contact list and serves one
//! more HTTP route:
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
use iroh_live_node::{PeerArea, PeerAreas};
use moq_net::Prefix;
use n0_error::{AnyError, e};
use tracing::warn;

mod access;
mod admission;
mod error;
mod iroh_sessions;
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
    pull::Limits as PullLimits,
    relay::{Relay, ShutdownTrigger, bind_endpoint},
};

/// The bundled web viewer, embedded at build time.
static WEB_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web/dist");

/// Configuration for the media relay server, as clap arguments.
///
/// A relay needs an access setting (see the crate docs). In code, start from
/// [`Config::default`], the empty command line, and set one.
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

    /// Bounds the pulls the media relay holds and starts.
    #[arg(skip)]
    pub pull_limits: PullLimits,

    /// The most iroh client sessions the media relay holds at once, 4,096 by default.
    ///
    /// An iroh identity costs nothing, so this cap, not the per-peer one,
    /// bounds how many sessions iroh clients hold together. It bounds the
    /// count, not memory: each session may hold up to moq-relay's client
    /// limits, and its connection up to 16 MiB that QUIC received but the
    /// media relay has not read yet, on an endpoint with
    /// [`MoqPreset`](iroh_live_node::MoqPreset). It leaves out unidentified
    /// clients, which moq-relay serves without a cap. A session counts once
    /// the policy admits it, and a cap of zero refuses every session.
    #[arg(skip = 4_096_usize)]
    pub max_iroh_sessions: usize,

    /// The most sessions the media relay holds at once with one iroh client, 8 by default.
    ///
    /// A session whose connection is closing no longer counts, so a client
    /// that reconnects at once is admitted. A cap of zero refuses every
    /// session.
    #[arg(skip = 8_usize)]
    pub max_iroh_sessions_per_peer: usize,

    /// Bounds how long a session may stay after its GOAWAY, at shutdown or when asked to reconnect.
    #[arg(long, value_name = "DURATION", default_value = "10s", value_parser = humantime::parse_duration)]
    pub drain_timeout: Duration,
}

/// The relay's auth settings: the `--auth-*`, `--rcan-*` and token flags.
#[derive(Args, Debug, Clone)]
#[non_exhaustive]
pub struct AuthConfig {
    /// Opens the relay: every session reads every broadcast, and no token is verified.
    ///
    /// Unidentified clients publish under `anon/`, iroh clients at their
    /// spots in `live`. Meant for local and development use; conflicts with
    /// every other access setting.
    #[arg(id = "auth_open", long = "auth-open")]
    pub open: bool,

    /// Verifies JWTs with the keys in this file, and makes the relay private.
    ///
    /// The file holds a JWK or JWK set, as `moq auth` writes them, and must be
    /// a regular file. On change the relay reloads it and ends, within a
    /// second, every session whose token no longer verifies.
    #[arg(id = "auth_key", long = "auth-key", value_name = "PATH")]
    pub key: Option<PathBuf>,

    /// Lets any session that may read a ticket's path pull it.
    ///
    /// A pull makes the relay dial an endpoint the client chose, so without
    /// this flag only an rcan chain that grants pulling may. Meant for local
    /// and development use.
    #[arg(id = "auth_open_pulls", long = "auth-open-pulls")]
    pub open_pulls: bool,

    /// Lets iroh clients also publish at their spots in the ungrouped peer areas, such as `live/<id>/...`.
    ///
    /// Any value but `none` makes the relay private.
    #[arg(
        id = "auth_own_paths",
        long = "auth-own-paths",
        value_name = "WHO",
        value_enum,
        default_value_t
    )]
    pub own_paths: OwnPathsFor,

    /// Lets sessions without a token publish under these prefixes, and makes the relay private.
    ///
    /// A prefix covers its path and every path beneath it; `""` covers every
    /// path. Wildcards are refused, and a publish prefix may not lie in or
    /// above a peer area, where only iroh clients publish, at their spots.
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

    /// Accepts rcan chains issued by this key from iroh clients, and makes the relay private.
    ///
    /// `KEY` is printed by `irl key`. Repeatable. A chain grants path `P` as
    /// the resource `moq/P/`: `read` subscribes, `write` publishes, and `read`
    /// with `use` pulls.
    #[arg(id = "rcan_principal", long = "rcan-principal", value_name = "KEY")]
    pub rcan_principals: Vec<iroh::PublicKey>,

    /// Refuses tokens that stay valid for longer than this, JWTs and rcan chains alike.
    ///
    /// Measured from when the token is presented; bounds the use of a leaked
    /// token. `never` ([`Duration::MAX`]) also accepts tokens without expiry.
    #[arg(long, value_name = "DURATION", default_value = "30d", value_parser = parse_lifetime)]
    pub max_token_lifetime: Duration,

    /// Bounds how long a session admitted with a token lasts.
    ///
    /// At this bound an iroh client gets a GOAWAY and reconnects with the same
    /// token; an unidentified client's session closes as expired.
    #[arg(long, value_name = "DURATION", default_value = "24h", value_parser = humantime::parse_duration)]
    pub max_session: Duration,

    /// Declares a peer area beside `live/{peer}` and `rooms/{group}/{peer}`, such as `studio/a/{peer}`.
    ///
    /// Inside a peer area an iroh client publishes only at its spot,
    /// `<prefix>/<its id>/...`, whatever its token grants, and a token that
    /// publishes above one is refused. `<prefix>/{group}/{peer}` declares a
    /// peer area for each group beneath `<prefix>`, as rooms use. Repeatable.
    /// The defaults stay, since nodes trust a media relay with `live` by
    /// default. On an open relay a peer area lies outside `anon/`, where
    /// unidentified clients publish.
    #[arg(id = "peer_area", long = "peer-area", value_name = "PATTERN")]
    pub peer_areas: Vec<PeerArea>,
}

impl AuthConfig {
    /// Returns the relay's peer areas: `live/{peer}`, `rooms/{group}/{peer}` and those of `--peer-area`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AccessConfig`] when a declaration overlaps another.
    pub fn peer_areas(&self) -> Result<PeerAreas, Error> {
        let rooms = PeerArea::per_group("rooms".parse().expect("a valid prefix"));
        let defaults = PeerAreas::default()
            .with_area(rooms)
            .expect("live and rooms lie apart");
        self.peer_areas
            .iter()
            .try_fold(defaults, |areas, area| areas.with_area(area.clone()))
            .map_err(|err| {
                e!(Error::AccessConfig {
                    message: format!("--peer-area: {err}"),
                })
            })
    }
}

/// Which iroh clients may also publish at their spots, the value of `--auth-own-paths`.
///
/// A client's spots here are those in the ungrouped peer areas,
/// `live/<id>/...` by default. This setting never covers a room path,
/// `rooms/<room id>/<id>/...`: a client publishes there only with a token
/// that names the room.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
#[non_exhaustive]
pub enum OwnPathsFor {
    /// No client: a token grants what it states, cut to the client's spots in the peer areas.
    #[default]
    None,
    /// Every client, with or without a token, which lets anyone publish.
    Everyone,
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
    /// Returns the config of an empty command line, which sets no access.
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
/// Prints the endpoint id, access and listen addresses to stdout.
///
/// # Errors
///
/// Fails with [`Error::AccessConfig`] before binding if the access settings
/// are missing or contradictory, and as [`bind_endpoint`] and [`Relay::bind`] do.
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
    println!("  needs a browser with WebTransport: Chromium, or Firefox 153+");
}

/// Returns `bind` with a port that is free over both UDP and TCP, when `bind` asks for any port.
///
/// The probe sockets close before moq-relay binds, so another process can
/// take the port in between, and the relay then fails to start.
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

/// Serves a file of the embedded web viewer, or a 404.
pub(crate) fn serve_embedded_file(path: &str) -> axum::response::Response {
    let mime = mime_from_path(path);
    match WEB_DIR.get_file(path) {
        Some(file) => (
            axum::http::StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, mime)],
            file.contents(),
        )
            .into_response(),
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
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

/// Returns the relay's default peer areas, for the crate's tests.
#[cfg(test)]
pub(crate) fn default_peer_areas() -> PeerAreas {
    AuthConfig::default()
        .peer_areas()
        .expect("the default peer areas are valid")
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
        assert_eq!(config.auth.own_paths, OwnPathsFor::Everyone);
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
        assert!(config.auth.key.is_none() && config.auth.own_paths == OwnPathsFor::None);
        assert_eq!(
            config.auth.max_session,
            parse(&[]).unwrap().auth.max_session
        );
        assert_eq!(config.drain_timeout, moq_relay::DEFAULT_DRAIN_TIMEOUT);
    }

    /// `--peer-area` adds to the fixed peer areas, and an overlapping one is refused.
    #[test]
    fn a_peer_area_flag_adds_to_live_and_rooms() {
        let config = parse(&[
            "--peer-area",
            "studio/a/{peer}",
            "--peer-area",
            "events/{group}/{peer}",
            "--peer-area",
            "live/{peer}",
        ])
        .expect("patterns");
        let areas = config.auth.peer_areas().expect("apart");
        let declared: Vec<String> = areas.iter().map(ToString::to_string).collect();
        for pattern in [
            "live/{peer}",
            "rooms/{group}/{peer}",
            "studio/a/{peer}",
            "events/{group}/{peer}",
        ] {
            assert!(declared.iter().any(|area| area == pattern), "{pattern}");
        }
        assert_eq!(declared.len(), 4, "{declared:?}");
        let config = parse(&["--peer-area", "live/eu/{peer}"]).expect("a pattern");
        let err = config.auth.peer_areas().expect_err("overlaps live");
        assert!(matches!(err, Error::AccessConfig { .. }), "{err:#}");
        parse(&["--peer-area", "studio"]).expect_err("not a pattern");
    }

    #[test]
    fn a_key_and_public_prefixes_combine() {
        parse(&["--auth-key", "k", "--auth-public-subscribe", "anon"]).expect("key and prefixes");
    }
}
