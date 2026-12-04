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
//! use clap::{CommandFactory, FromArgMatches, Parser};
//!
//! #[derive(Parser)]
//! struct Cli {
//!     #[command(flatten)]
//!     relay: iroh_live_relay::Config,
//! }
//!
//! # async fn main_() -> Result<(), iroh_live_relay::Error> {
//! let matches = Cli::command().get_matches();
//! let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|err| err.exit());
//! // Reads `--config`, under the flags given on the command line.
//! iroh_live_relay::run(cli.relay.merge_file(&matches)?).await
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
//! use iroh_live_relay::{Config, RcanPrincipal, Relay};
//!
//! let mut config = Config::default();
//! config.auth.rcan.principals = vec![RcanPrincipal::new(team)];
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
use clap::{ArgMatches, Args, FromArgMatches, parser::ValueSource};
use include_dir::{Dir, include_dir};
use iroh::protocol::Router;
use moq_auth::lease;
use moq_ext_access::policy::Chain;
use moq_net::Prefix;
use moq_relay::auth::Admissions;
use n0_error::{AnyError, e};
use n0_future::task::{AbortOnDropHandle, JoinSet};
use serde::Deserialize;
use tracing::{debug, info, warn};

mod access;
#[cfg(feature = "acme")]
mod acme;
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
    tokens::RcanPrincipal,
};

/// The bundled web viewer, embedded at build time.
static WEB_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web/dist");

/// Configuration for the media relay server, as clap arguments.
///
/// A relay needs an access setting: `--auth-open`, or any other `--auth-*`
/// or `--rcan-*` flag, which makes it private, see the crate docs. Start
/// from [`Config::default`], which holds the command line's defaults, to
/// build one in code, and set an access setting on it.
#[derive(Args, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
    /// Reads settings from this TOML file, below the flags on the command line.
    ///
    /// The auth settings go in an `[auth]` table, see [`AuthConfig`], and
    /// an unknown key is an error. A flag on the command line replaces the
    /// file's value, a list included. Applied by [`Config::merge_file`].
    #[arg(long = "config", value_name = "PATH")]
    #[serde(skip)]
    pub config_file: Option<PathBuf>,

    /// Bind address for WebTransport over QUIC.
    #[arg(long, default_value = "[::]:4443")]
    pub bind: SocketAddr,

    /// Bind address for the web viewer over HTTP.
    ///
    /// Defaults to the --bind address, over TCP, unless the relay has a
    /// certificate of its own, which serves the viewer over HTTPS instead.
    /// Next to --tls-cert or --tls-acme, the viewer on this port cannot
    /// connect, since browsers pin only certificates valid for two weeks at
    /// most.
    #[arg(long)]
    pub http_bind: Option<SocketAddr>,

    /// Serves WebTransport and HTTPS with the certificate chain in this PEM file, instead of a self-signed one.
    ///
    /// Needs --tls-key. The relay reads both files again when they change,
    /// so a renewed certificate takes effect without a restart.
    #[arg(long, value_name = "PATH")]
    pub tls_cert: Option<PathBuf>,

    /// The private key of --tls-cert, in a PEM file.
    #[arg(long, value_name = "PATH")]
    pub tls_key: Option<PathBuf>,

    /// Gets the certificate for this domain from Let's Encrypt over ACME, instead of a self-signed one.
    ///
    /// Repeat it for more domains, which share one certificate. The CA
    /// checks that the relay holds each domain with a TLS-ALPN-01 challenge
    /// on TCP port 443 of the domain, which the relay answers on its HTTPS
    /// listener: --https-bind, else the --bind address over TCP. The relay
    /// keeps the certificate in --tls-acme-cache and renews it before it
    /// expires. It contradicts --tls-cert.
    #[arg(long, value_name = "DOMAIN")]
    pub tls_acme: Vec<String>,

    /// The email address of the ACME account, for the CA to reach the operator.
    #[arg(long, value_name = "EMAIL")]
    pub tls_acme_contact: Option<String>,

    /// The directory that keeps the ACME account key and certificate across restarts.
    ///
    /// Defaults to `acme/` in the relay's data directory, next to its iroh
    /// key. Without it, each start orders a new certificate, and Let's
    /// Encrypt's rate limits allow only a few of those a week.
    #[arg(long, value_name = "DIR")]
    pub tls_acme_cache: Option<PathBuf>,

    /// Gets an untrusted test certificate from Let's Encrypt's staging CA, for trying out --tls-acme.
    ///
    /// Staging has far higher rate limits than production. Browsers do not
    /// trust its certificates.
    #[arg(long)]
    pub tls_acme_staging: bool,

    /// The directory URL of an ACME CA other than Let's Encrypt.
    #[arg(long, value_name = "URL", conflicts_with = "tls_acme_staging")]
    pub tls_acme_directory: Option<url::Url>,

    /// Trusts the CA certificates in this PEM file, and only them, for the HTTPS of --tls-acme-directory.
    ///
    /// For a private ACME CA whose server certificate the public roots do not sign.
    #[arg(long, value_name = "PATH")]
    pub tls_acme_ca: Option<PathBuf>,

    /// Bind address for the web viewer over HTTPS, with the --tls-cert or --tls-acme certificate.
    ///
    /// Defaults to the --bind address, over TCP, when --tls-cert or
    /// --tls-acme is set.
    #[arg(long)]
    pub https_bind: Option<SocketAddr>,

    /// moq-relay's own settings, from the `[moq]` table of a config file.
    ///
    /// The table takes the keys of moq-relay's config file, such as `cache`,
    /// `limits`, `quic`, `internal`, `stats`, `cluster` and `drain_timeout`,
    /// and refuses the ones the relay sets itself: the listeners, TLS, auth,
    /// logging and socket handoff. It refuses LAN discovery too, whose peers
    /// moq-relay admits to every path without the relay's access settings.
    /// [`Relay::bind`] replaces those in code too.
    #[arg(skip)]
    #[serde(deserialize_with = "moq_settings")]
    pub moq: moq_relay::Config,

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

    /// Bounds the pulls the media relay holds and starts.
    #[arg(skip)]
    #[serde(skip)]
    pub pull_limits: PullLimits,
}

/// The relay's auth settings: the `--auth-*`, `--rcan-*` and token flags, or the `[auth]` table of a config file.
///
/// In the file each key is a field's name, so `--auth-own-paths` is
/// `own_paths`. The `--auth-public-*` flags go in an `[auth.public]` table
/// and the `--rcan-*` flags in `[auth.rcan]`.
#[derive(Args, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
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
    #[serde(deserialize_with = "lifetime")]
    pub max_token_lifetime: Duration,

    /// Bounds how long a session admitted with a token lasts.
    ///
    /// At this bound the relay sends an iroh client a GOAWAY, and the client
    /// dials a new session with the same token. A browser's session closes as
    /// expired, and the viewer dials again.
    #[arg(long, value_name = "DURATION", default_value = "24h", value_parser = humantime::parse_duration)]
    #[serde(deserialize_with = "duration")]
    pub max_session: Duration,
}

/// Which iroh clients also publish at their own paths, as `--auth-own-paths` takes it.
///
/// Their own paths are `live/<id>/...` and `rooms/<id>/...`, which name the
/// client's endpoint id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum OwnPaths {
    /// No client: a token grants exactly what it states.
    #[default]
    None,
    /// Clients whose token may grant every path: a JWT rooted at `/` from a key without a scope, or a chain from a principal without a root.
    Tokens,
    /// Every client, with a token or without. Anyone can make a new endpoint id, so anyone may publish.
    Everyone,
}

/// What sessions without a token may do: the `--auth-public-*` flags, or the `[auth.public]` table.
///
/// Any of them makes the relay private. A prefix covers its path and every
/// path beneath it, and `""` covers every path. Wildcards are refused. A
/// publish prefix may not reach `live/<id>/...` or `rooms/<id>/...`, whose
/// paths name an iroh publisher.
#[derive(Args, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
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

/// The rcan capability chains the relay accepts: the `--rcan-*` flags, or the `[auth.rcan]` table.
#[derive(Args, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct RcanConfig {
    /// Accepts rcan capability chains that this key issued, from iroh clients, and makes the relay private.
    ///
    /// `KEY` is the principal's key as `irl key` prints it, and `ROOT` an
    /// optional literal path that limits what its chains grant. An `@` with
    /// nothing after it is refused. Repeatable, once per key.
    /// A chain grants the moq path `P` as the resource `moq/P/`: `read`
    /// subscribes, `write` publishes, and `read` with `use` pulls.
    #[arg(
        id = "rcan_principal",
        long = "rcan-principal",
        value_name = "KEY[@ROOT]"
    )]
    pub principals: Vec<RcanPrincipal>,

    /// Refuses rcan capability chains that hold a link this file lists.
    ///
    /// One link per line, as `irl rcan revoke` prints it, and `#` comments.
    /// Any other line refuses the file. The relay reads it every second and
    /// closes the sessions it now refuses. A list that drops a link applies
    /// once a second check reads the same file, so replace it by renaming a
    /// new file over it.
    #[arg(id = "rcan_revoked", long = "rcan-revoked", value_name = "PATH")]
    pub revoked: Option<PathBuf>,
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

/// Defines the merge of a config file's settings, and lists them for a test.
macro_rules! file_settings {
    ($($id:literal => $($field:ident).+),* $(,)?) => {
        /// The settings a config file sets, by their clap ids.
        #[cfg(test)]
        const FILE_SETTINGS: &[&str] = &[$($id),*];

        impl Config {
            /// Takes each setting from `file` that `matches` did not set on the command line.
            fn take_file_settings(&mut self, file: Self, matches: &ArgMatches) {
                $(
                    if matches.value_source($id) != Some(ValueSource::CommandLine) {
                        self.$($field).+ = file.$($field).+;
                    }
                )*
            }
        }
    };
}

file_settings!(
    "bind" => bind,
    "http_bind" => http_bind,
    "tls_cert" => tls_cert,
    "tls_key" => tls_key,
    "tls_acme" => tls_acme,
    "tls_acme_contact" => tls_acme_contact,
    "tls_acme_cache" => tls_acme_cache,
    "tls_acme_staging" => tls_acme_staging,
    "tls_acme_directory" => tls_acme_directory,
    "tls_acme_ca" => tls_acme_ca,
    "https_bind" => https_bind,
    "auth_open" => auth.open,
    "auth_key" => auth.key,
    "auth_url" => auth.url,
    "auth_own_paths" => auth.own_paths,
    "auth_public_publish" => auth.public.publish,
    "auth_public_subscribe" => auth.public.subscribe,
    "rcan_principal" => auth.rcan.principals,
    "rcan_revoked" => auth.rcan.revoked,
    "max_token_lifetime" => auth.max_token_lifetime,
    "max_session" => auth.max_session,
    "open_pulls" => open_pulls,
);

impl Config {
    /// Fills in the settings of [`config_file`](Self::config_file) that the command line did not set.
    ///
    /// `matches` is the command line this config was parsed from, which tells
    /// the flags given from the defaults. [`run`] refuses a config whose file
    /// was not merged.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or parsed, or sets `auth.url` next to
    /// public prefixes, which the command line refuses too.
    pub fn merge_file(mut self, matches: &ArgMatches) -> Result<Self, Error> {
        let Some(path) = self.config_file.take() else {
            return Ok(self);
        };
        let file_error = |message: String| {
            e!(Error::ConfigFile {
                path: path.clone(),
                message
            })
        };
        let text = std::fs::read_to_string(&path).map_err(|err| file_error(err.to_string()))?;
        let mut file: Self =
            toml::from_str(&text).map_err(|err| file_error(toml_error(&text, &err)))?;
        // No flag sets the `[moq]` table.
        self.moq = std::mem::take(&mut file.moq);
        self.take_file_settings(file, matches);
        let public = &self.auth.public;
        if self.auth.url.is_some() && !(public.publish.is_empty() && public.subscribe.is_empty()) {
            return Err(file_error(
                "auth.url takes no public prefixes, as on the command line".to_owned(),
            ));
        }
        Ok(self)
    }
}

/// The keys of moq-relay's config that the `[moq]` table refuses, each with why.
const REFUSED_MOQ_SETTINGS: &[(&[&str], &str)] = &[
    (&["listen", "bind"], "is set by --bind"),
    (
        &["listen", "tcp"],
        "is not supported: the relay's listeners are --bind, --http-bind and --https-bind",
    ),
    (
        &["listen", "unix"],
        "is not supported: the relay's listeners are --bind, --http-bind and --https-bind",
    ),
    (&["listen", "tls", "cert"], "is set by --tls-cert"),
    (&["listen", "tls", "key"], "is set by --tls-key"),
    (
        &["listen", "tls", "generate"],
        "is set by the relay, which generates a certificate without --tls-cert or --tls-acme",
    ),
    (&["web", "http", "listen"], "is set by --http-bind"),
    (&["web", "https", "listen"], "is set by --https-bind"),
    (&["web", "https", "cert"], "is set by --tls-cert"),
    (&["web", "https", "key"], "is set by --tls-key"),
    (
        &["web", "ws"],
        "is set by the relay, whose web viewer shares the WebSocket routes",
    ),
    (&["auth"], "is set by the --auth-* and --rcan-* settings"),
    (&["file"], "is set by --config"),
    (&["log"], "is set by RUST_LOG"),
    (
        &["handoff"],
        "is not supported: the relay's iroh endpoint cannot be handed on",
    ),
    (
        &["cluster", "lan"],
        "is not supported: moq-relay lets a LAN peer read and publish every path, past the \
         relay's access settings",
    ),
];

/// Parses the `[moq]` table into moq-relay's config, and refuses the keys in [`REFUSED_MOQ_SETTINGS`].
fn moq_settings<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<moq_relay::Config, D::Error> {
    let table = toml::Table::deserialize(deserializer)?;
    for (key, why) in REFUSED_MOQ_SETTINGS {
        let (first, rest) = key.split_first().expect("a key");
        let mut value = table.get(*first);
        for part in rest {
            value = value.and_then(|value| value.get(part));
        }
        if value.is_some() {
            return Err(serde::de::Error::custom(format!(
                "moq.{} {why}",
                key.join(".")
            )));
        }
    }
    toml::Value::Table(table)
        .try_into()
        .map_err(serde::de::Error::custom)
}

/// Describes a TOML error in `text` by its line and column, without quoting the line.
///
/// The line may hold a secret, such as the password of `auth.url`, and the
/// error goes to stderr and the log.
fn toml_error(text: &str, err: &toml::de::Error) -> String {
    let Some(span) = err.span() else {
        return err.message().to_owned();
    };
    let before = text.get(..span.start).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |last| last.chars().count())
        + 1;
    format!("line {line}, column {column}: {}", err.message())
}

/// Parses a duration as `--max-session` does, such as `12h`.
fn duration<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    let text = String::deserialize(deserializer)?;
    humantime::parse_duration(&text).map_err(serde::de::Error::custom)
}

/// Parses a token lifetime as `--max-token-lifetime` does: a duration, or `never`.
fn lifetime<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_lifetime(&text).map_err(serde::de::Error::custom)
}

/// Parses a duration such as `7d`, or `never` for [`Duration::MAX`].
fn parse_lifetime(text: &str) -> Result<Duration, humantime::DurationError> {
    match text {
        "never" => Ok(Duration::MAX),
        text => humantime::parse_duration(text),
    }
}

impl Config {
    /// Refuses a config whose file was not merged, or whose access or listener settings contradict each other.
    fn check(&self) -> Result<(), Error> {
        let listen_error = |message: &str| {
            Err(e!(Error::ListenConfig {
                message: message.to_owned()
            }))
        };
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            return listen_error("--tls-cert and --tls-key go together");
        }
        if !self.tls_acme.is_empty() && self.tls_cert.is_some() {
            return listen_error(
                "--tls-acme gets a certificate, --tls-cert names one: choose one of them",
            );
        }
        if self.https_bind.is_some() && self.tls_cert.is_none() && self.tls_acme.is_empty() {
            return listen_error("--https-bind needs --tls-cert and --tls-key, or --tls-acme");
        }
        self.check_acme()?;
        // moq-relay reports a verified client certificate to whoever decides,
        // and only an auth server reads it: `admit` would let a client in
        // without one, as though the CA were not there.
        let moq = &self.moq;
        let client_ca = !(moq.listen.tls.root.is_empty()
            && moq.web.https.root.is_empty()
            && moq.cluster.listen.root.is_empty());
        if client_ca && self.auth.url.is_none() {
            return listen_error(
                "moq.listen.tls.root, moq.web.https.root and moq.cluster.listen.root verify \
                 client certificates, which only an --auth-url server weighs; remove them, or \
                 decide sessions with --auth-url",
            );
        }
        if let Some(path) = &self.config_file {
            return Err(e!(Error::ConfigFile {
                path: path.clone(),
                message: "not read yet; call Config::merge_file with the command line first"
                    .to_owned(),
            }));
        }
        self.validate()
    }
}

impl Config {
    /// Refuses ACME settings without --tls-acme, or a domain the CA cannot validate.
    fn check_acme(&self) -> Result<(), Error> {
        let listen_error = |message: String| Err(e!(Error::ListenConfig { message }));
        if self.tls_acme.is_empty() {
            for (flag, set) in [
                ("--tls-acme-contact", self.tls_acme_contact.is_some()),
                ("--tls-acme-cache", self.tls_acme_cache.is_some()),
                ("--tls-acme-staging", self.tls_acme_staging),
                ("--tls-acme-directory", self.tls_acme_directory.is_some()),
                ("--tls-acme-ca", self.tls_acme_ca.is_some()),
            ] {
                if set {
                    return listen_error(format!("{flag} needs --tls-acme"));
                }
            }
            return Ok(());
        }
        if !cfg!(feature = "acme") {
            return listen_error(
                "--tls-acme needs a relay built with the `acme` feature, which a crypto-rind \
                 build leaves off"
                    .to_owned(),
            );
        }
        if self.tls_acme_staging && self.tls_acme_directory.is_some() {
            return listen_error(
                "--tls-acme-staging picks Let's Encrypt's staging CA, --tls-acme-directory \
                 another CA: choose one of them"
                    .to_owned(),
            );
        }
        if self.tls_acme_ca.is_some() && self.tls_acme_directory.is_none() {
            return listen_error(
                "--tls-acme-ca needs --tls-acme-directory, since Let's Encrypt has a public \
                 certificate"
                    .to_owned(),
            );
        }
        for domain in &self.tls_acme {
            if let Some(why) = acme_domain_error(domain) {
                return listen_error(format!("--tls-acme {domain:?}: {why}"));
            }
        }
        if let Some(contact) = &self.tls_acme_contact {
            let address = contact.strip_prefix("mailto:").unwrap_or(contact);
            if !address.contains('@') || address.contains(char::is_whitespace) {
                return listen_error(format!(
                    "--tls-acme-contact {contact:?} is not an email address"
                ));
            }
        }
        Ok(())
    }

    /// Returns the ACME settings, with the cache defaulting into the data directory, if --tls-acme is set.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NoDataDir`] if the cache has no directory.
    #[cfg(feature = "acme")]
    fn acme_settings(&self) -> Result<Option<AcmeSettings>, Error> {
        if self.tls_acme.is_empty() {
            return Ok(None);
        }
        let cache = match &self.tls_acme_cache {
            Some(cache) => cache.clone(),
            None => relay::data_dir()?.join("acme"),
        };
        let directory = match (&self.tls_acme_directory, self.tls_acme_staging) {
            (Some(url), _) => AcmeDirectory::Url(url.clone()),
            (None, true) => AcmeDirectory::LetsEncryptStaging,
            (None, false) => AcmeDirectory::LetsEncrypt,
        };
        Ok(Some(AcmeSettings {
            domains: self.tls_acme.clone(),
            contact: self.tls_acme_contact.as_ref().map(|contact| {
                contact
                    .strip_prefix("mailto:")
                    .unwrap_or(contact)
                    .to_owned()
            }),
            cache,
            directory,
            ca: self.tls_acme_ca.clone(),
        }))
    }
}

/// Says why the CA cannot validate `domain` over TLS-ALPN-01, if it cannot.
fn acme_domain_error(domain: &str) -> Option<&'static str> {
    if domain.is_empty() {
        Some("is empty")
    } else if domain.starts_with("*.") {
        Some("a wildcard needs a DNS-01 challenge, which the relay does not answer")
    } else if domain.parse::<std::net::IpAddr>().is_ok() {
        Some("the relay gets certificates for domain names, not IP addresses")
    } else if domain.contains(['/', ':', '@']) || domain.contains(char::is_whitespace) {
        Some("is not a domain name; give it without a scheme, port or path")
    } else {
        None
    }
}

/// The resolved ACME settings of a [`Config`].
#[cfg(feature = "acme")]
#[derive(Debug, Clone)]
pub(crate) struct AcmeSettings {
    /// The domains the certificate names.
    pub(crate) domains: Vec<String>,
    /// The account's email address, without `mailto:`.
    pub(crate) contact: Option<String>,
    /// Keeps the account key and the certificate.
    pub(crate) cache: PathBuf,
    /// The CA's directory.
    pub(crate) directory: AcmeDirectory,
    /// The only roots trusted for the directory's HTTPS, if set.
    pub(crate) ca: Option<PathBuf>,
}

/// The ACME directory the relay orders from.
#[cfg(feature = "acme")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AcmeDirectory {
    /// Let's Encrypt's production CA.
    LetsEncrypt,
    /// Let's Encrypt's staging CA, whose certificates no browser trusts.
    LetsEncryptStaging,
    /// Another CA.
    Url(url::Url),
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
/// contradict each other, and with [`Error::ListenConfig`] if the listener or
/// TLS settings do, before it binds anything, and as [`bind_endpoint`] and
/// [`Relay::bind`] do.
pub async fn run(config: Config) -> Result<(), Error> {
    config.check()?;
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
    for line in access.summary() {
        println!("{line}");
    }
    for warning in access.warnings() {
        println!("warning: {warning}");
    }
    let quic_port = relay.quic_addr().port();
    // The e2e test fixtures parse this line.
    if let Some(http) = relay.http_addr() {
        println!("http port: {}", http.port());
    }
    // The page dials the port it was served from.
    let page = match (relay.https_addr(), relay.http_addr()) {
        (Some(https), _) => {
            println!("https port: {}", https.port());
            let port = match https.port() {
                443 => String::new(),
                port => format!(":{port}"),
            };
            match relay.acme_domains() {
                // The certificate names the host, which the relay does not know.
                [] => println!(
                    "iroh-live relay listening at https://<host>{port}, the host its certificate names"
                ),
                [domain, ..] => {
                    println!("iroh-live relay listening at https://{domain}{port}");
                    println!(
                        "  certificate over ACME for {}, once the CA validated TCP port 443",
                        relay.acme_domains().join(", ")
                    );
                    if https.port() != 443 {
                        println!(
                            "warning: the ACME CA validates on TCP port 443; forward it to TCP {}",
                            https.port()
                        );
                    }
                }
            }
            Some(https.port())
        }
        (None, Some(http)) => {
            // Plain `http`: the page pins the QUIC certificate's fingerprint
            // from `/certificate.sha256`, so the browser never prompts.
            println!(
                "iroh-live relay listening at http://localhost:{}",
                http.port()
            );
            Some(http.port())
        }
        (None, None) => None,
    };
    match page {
        Some(port) if port == quic_port => {
            println!("  WebTransport on UDP {quic_port}; the page above connects to it for you");
        }
        Some(port) => {
            println!("  WebTransport on UDP {quic_port}, web viewer on TCP {port}");
        }
        None => println!("  WebTransport on UDP {quic_port}"),
    }
    println!("  needs a browser with WebTransport: Chromium, or Firefox 153+");
    if let Some(internal) = relay.internal_addr() {
        println!("  metrics and sessions at http://{internal}/metrics");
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

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};
    use iroh::SecretKey;
    use moq_net::Prefix;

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

    /// Returns the first TOML example of the guide on running a media relay.
    fn documented_config() -> String {
        let page = include_str!("../../docs/guides/run-relay.md");
        let (_, rest) = page.split_once("```toml\n").expect("a TOML example");
        let (example, _) = rest.split_once("```").expect("a closed block");
        example.to_owned()
    }

    /// Parses `args` and merges the config file they name.
    fn parse_with_file(args: &[&str]) -> Result<Config, Error> {
        let matches = Cli::command()
            .try_get_matches_from(std::iter::once("relay").chain(args.iter().copied()))
            .expect("valid flags");
        let cli = Cli::from_arg_matches(&matches).expect("valid flags");
        cli.relay.merge_file(&matches)
    }

    /// The `[moq]` table reaches moq-relay's config, and a key the relay sets itself is refused.
    #[test]
    fn the_moq_table_takes_moq_relay_settings_but_not_the_relays_own() {
        let config: Config = toml::from_str(
            "[moq]\ndrain_timeout = \"3s\"\n[moq.limits.client]\nannounces = 7\n\
             [moq.internal]\nlisten = \"127.0.0.1:9100\"\n",
        )
        .expect("moq settings");
        assert_eq!(config.moq.limits.client.announces, 7);
        assert_eq!(
            config.moq.internal.listen,
            Some("127.0.0.1:9100".parse().unwrap())
        );
        for (table, flag) in [
            ("[moq.listen]\nbind = \"[::]:443\"", "--bind"),
            ("[moq.listen.tls]\ncert = \"a.pem\"", "--tls-cert"),
            ("[moq.web]\nws = true", "WebSocket"),
            ("[moq.auth]\npublic = [\"\"]", "--auth-*"),
            ("[moq.log]\nlevel = \"debug\"", "RUST_LOG"),
        ] {
            let err = toml::from_str::<Config>(table)
                .expect_err(table)
                .to_string();
            assert!(err.contains(flag), "{table}: {err}");
        }
        assert!(toml::from_str::<Config>("[moq]\nnot_a_setting = 1").is_err());
    }

    /// LAN discovery is refused, since moq-relay grants a LAN peer every path without asking `admit`.
    #[test]
    fn the_moq_table_refuses_lan_discovery() {
        let err = toml::from_str::<Config>("[moq.cluster.lan]\nenabled = true")
            .expect_err("LAN discovery")
            .to_string();
        assert!(err.contains("moq.cluster.lan"), "{err}");
        let mut config = Config::default();
        config.moq.cluster.lan.enabled = true;
        assert!(
            !relay::moq_config(&config, None)
                .unwrap()
                .cluster
                .lan
                .enabled
        );
    }

    /// moq-relay's plain TCP and Unix socket listeners are refused, since the relay owns its listeners.
    #[test]
    fn the_moq_table_refuses_the_stream_listeners() {
        for table in [
            "[moq.listen.tcp]\nbind = \"[::]:4444\"",
            "[moq.listen.unix]\nbind = \"/run/relay.sock\"",
        ] {
            let err = toml::from_str::<Config>(table)
                .expect_err(table)
                .to_string();
            assert!(err.contains("--bind"), "{table}: {err}");
        }
        let mut config = Config::default();
        config.moq.listen.tcp.bind = Some("[::]:4444".parse().unwrap());
        assert!(
            relay::moq_config(&config, None)
                .unwrap()
                .listen
                .tcp
                .bind
                .is_none()
        );
    }

    /// A client CA is refused unless an auth server weighs the certificates it verifies.
    #[test]
    fn a_client_ca_needs_an_auth_server() {
        let with_root = |url: Option<&str>, set: fn(&mut moq_relay::Config)| {
            let mut config = Config::default();
            match url {
                Some(url) => config.auth.url = Some(url.parse().expect("a URL")),
                None => config.auth.open = true,
            }
            set(&mut config.moq);
            config.check()
        };
        let roots: [fn(&mut moq_relay::Config); 3] = [
            |moq| moq.listen.tls.root = vec!["ca.pem".into()],
            |moq| moq.web.https.root = vec!["ca.pem".into()],
            |moq| moq.cluster.listen.root = vec!["ca.pem".into()],
        ];
        for set in roots {
            let err = with_root(None, set).expect_err("a CA that nothing weighs");
            assert!(matches!(err, Error::ListenConfig { .. }), "{err:#}");
            assert!(err.to_string().contains("--auth-url"), "{err:#}");
            with_root(Some("https://auth.example"), set).expect("a CA for the auth server");
        }
    }

    /// The `[moq]` example in the relay reference parses.
    #[test]
    fn the_documented_moq_table_parses() {
        let page = include_str!("../../docs/reference/relay.md");
        let (_, rest) = page
            .split_once("### moq-relay settings")
            .expect("the section");
        let (_, rest) = rest.split_once("```toml\n").expect("a TOML example");
        let (example, _) = rest.split_once("```").expect("a closed block");
        let config: Config = toml::from_str(example).expect("the example parses");
        assert!(config.moq.internal.listen.is_some());
        assert_eq!(config.moq.cluster.connect.len(), 1);
    }

    /// A certificate needs its key, and HTTPS needs a certificate.
    #[test]
    fn the_tls_flags_go_together() {
        parse(&["--tls-cert", "c.pem", "--tls-key", "k.pem"]).expect("a pair");
        parse(&[
            "--tls-cert",
            "c.pem",
            "--tls-key",
            "k.pem",
            "--https-bind",
            "[::]:443",
        ])
        .expect("with HTTPS");
        for args in [
            &["--tls-cert", "c.pem"][..],
            &["--tls-key", "k.pem"],
            &["--https-bind", "[::]:443"],
        ] {
            let mut config = parse(args).expect("checked later, with the file merged");
            config.auth.open = true;
            assert!(
                matches!(config.check(), Err(Error::ListenConfig { .. })),
                "{args:?}"
            );
        }
    }

    /// The certificate may come from the file while the command line sets its listener.
    #[test]
    fn the_tls_settings_may_split_between_file_and_command_line() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("relay.toml");
        std::fs::write(&path, "tls_cert = \"c.pem\"\ntls_key = \"k.pem\"\n")
            .expect("writes the file");
        let file = path.to_str().expect("a UTF-8 path");
        let config = parse_with_file(&["--config", file, "--https-bind", "[::]:443"])
            .expect("the file's certificate");
        assert!(config.tls_cert.is_some() && config.https_bind.is_some());
    }

    /// The example in the docs parses, so it stays in sync with the settings.
    #[test]
    fn the_documented_config_file_parses() {
        let team = SecretKey::from_bytes(&[3; 32]).public();
        let text = documented_config().replace("TEAM_KEY", &team.to_string());
        let config: Config = toml::from_str(&text).expect("the example parses");
        assert!(config.auth.key.is_some());
        assert_eq!(config.auth.rcan.principals, [RcanPrincipal::new(team)]);
        assert!(config.auth.rcan.revoked.is_some());
        assert_eq!(config.auth.own_paths, OwnPaths::Tokens);
        assert_eq!(
            config.auth.public.subscribe,
            ["demo".parse::<Prefix>().unwrap()]
        );
        assert_eq!(config.auth.max_session, Duration::from_secs(12 * 3600));
        assert_eq!(
            config.auth.max_token_lifetime,
            Duration::from_secs(7 * 24 * 3600)
        );
        // Left out, a setting keeps the command line's default.
        assert_eq!(config.bind, Config::default().bind);
    }

    /// A config file that does not parse is named by line and column, never by its text.
    #[test]
    fn a_config_parse_error_does_not_print_the_line() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("relay.toml");
        std::fs::write(
            &path,
            "[auth]\nurl = \"https://relay:hunter2@auth.example/\" +\n",
        )
        .expect("writes the file");
        let file = path.to_str().expect("a UTF-8 path");
        let err = parse_with_file(&["--config", file]).expect_err("does not parse");
        let text = format!("{err:#}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("line 2"), "{text}");
    }

    /// Every flag but `--config` itself is a setting of the file.
    #[test]
    fn every_flag_is_a_file_setting() {
        let command = <Config as Args>::augment_args(clap::Command::new("relay"));
        let mut flags: Vec<&str> = command
            .get_arguments()
            .map(|arg| arg.get_id().as_str())
            .filter(|id| *id != "config_file")
            .collect();
        let mut settings = FILE_SETTINGS.to_vec();
        flags.sort_unstable();
        settings.sort_unstable();
        assert_eq!(flags, settings);
    }

    /// Checks `args` with an access setting, as `run` does once the file is merged.
    fn check_args(args: &[&str]) -> Result<Config, Error> {
        let mut config = parse(args).expect("valid flags");
        config.auth.open = true;
        config.check().map(|()| config)
    }

    /// `--tls-acme` takes domains, alone or with `--https-bind`, and its other flags need it.
    #[test]
    fn the_acme_flags_need_tls_acme() {
        for args in [
            &["--tls-acme", "relay.example.com"][..],
            &["--tls-acme", "a.example.com", "--tls-acme", "b.example.com"],
            &[
                "--tls-acme",
                "relay.example.com",
                "--https-bind",
                "[::]:443",
            ],
            &[
                "--tls-acme",
                "relay.example.com",
                "--tls-acme-contact",
                "ops@example.com",
                "--tls-acme-cache",
                "acme",
                "--tls-acme-staging",
            ],
            &[
                "--tls-acme",
                "relay.example.com",
                "--tls-acme-directory",
                "https://ca.internal/acme/directory",
                "--tls-acme-ca",
                "ca.pem",
            ],
        ] {
            let checked = check_args(args);
            match cfg!(feature = "acme") {
                true => {
                    checked.unwrap_or_else(|err| panic!("{args:?}: {err:#}"));
                }
                false => assert!(
                    matches!(checked, Err(Error::ListenConfig { .. })),
                    "{args:?} without the acme feature"
                ),
            }
        }
        for args in [
            &["--tls-acme-contact", "ops@example.com"][..],
            &["--tls-acme-cache", "acme"],
            &["--tls-acme-staging"],
            &["--tls-acme-directory", "https://ca.internal/acme/directory"],
            &["--tls-acme-ca", "ca.pem"],
        ] {
            assert!(
                matches!(check_args(args), Err(Error::ListenConfig { .. })),
                "{args:?}"
            );
        }
    }

    /// `--tls-acme` contradicts `--tls-cert`, and refuses what the CA cannot validate.
    #[test]
    fn tls_acme_refuses_contradictions_and_bad_domains() {
        let acme = |rest: &[&str]| {
            let mut args = vec!["--tls-acme"];
            args.extend_from_slice(rest);
            check_args(&args)
        };
        for rest in [
            &[
                "relay.example.com",
                "--tls-cert",
                "c.pem",
                "--tls-key",
                "k.pem",
            ][..],
            &["*.example.com"],
            &["192.0.2.1"],
            &["https://relay.example.com"],
            &["relay.example.com:443"],
            &[""],
            &["relay.example.com", "--tls-acme-contact", "not-an-email"],
            &["relay.example.com", "--tls-acme-ca", "ca.pem"],
        ] {
            assert!(
                matches!(acme(rest), Err(Error::ListenConfig { .. })),
                "{rest:?}"
            );
        }
        // clap refuses both on the command line, and `check` both from a file.
        assert!(
            parse(&[
                "--tls-acme",
                "relay.example.com",
                "--tls-acme-staging",
                "--tls-acme-directory",
                "https://ca.internal/dir",
            ])
            .is_err()
        );
        let mut config: Config = toml::from_str(
            "tls_acme = [\"relay.example.com\"]\ntls_acme_staging = true\n\
             tls_acme_directory = \"https://ca.internal/dir\"\n[auth]\nopen = true\n",
        )
        .expect("the file's keys");
        assert!(matches!(config.check(), Err(Error::ListenConfig { .. })));
        config.tls_acme_staging = false;
        assert_eq!(config.check().is_ok(), cfg!(feature = "acme"));
    }

    /// The ACME settings default to Let's Encrypt with the cache in the data directory.
    #[cfg(feature = "acme")]
    #[test]
    fn acme_settings_default_to_lets_encrypt_and_the_data_dir() {
        let config = check_args(&["--tls-acme", "relay.example.com"]).expect("checked");
        let settings = config.acme_settings().expect("settings").expect("ACME");
        assert_eq!(settings.domains, ["relay.example.com"]);
        assert_eq!(settings.directory, AcmeDirectory::LetsEncrypt);
        assert_eq!(
            settings.cache,
            relay::data_dir().expect("a data dir").join("acme")
        );
        assert_eq!(settings.contact, None);

        let config = check_args(&[
            "--tls-acme",
            "relay.example.com",
            "--tls-acme-staging",
            "--tls-acme-contact",
            "mailto:ops@example.com",
            "--tls-acme-cache",
            "/var/lib/relay/acme",
        ])
        .expect("checked");
        let settings = config.acme_settings().expect("settings").expect("ACME");
        assert_eq!(settings.directory, AcmeDirectory::LetsEncryptStaging);
        assert_eq!(settings.contact.as_deref(), Some("ops@example.com"));
        assert_eq!(settings.cache, PathBuf::from("/var/lib/relay/acme"));

        let none = check_args(&[]).expect("checked");
        assert!(none.acme_settings().expect("settings").is_none());
    }

    /// A resolver serves QUIC and HTTPS in place of files, and the HTTPS listener answers the ACME challenge.
    #[test]
    fn a_resolver_serves_quic_and_https() {
        #[derive(Debug)]
        struct NoCert;
        impl rustls::server::ResolvesServerCert for NoCert {
            fn resolve(
                &self,
                _: rustls::server::ClientHello<'_>,
            ) -> Option<Arc<rustls::sign::CertifiedKey>> {
                None
            }
        }
        let mut config = check_args(&["--bind", "127.0.0.1:4443"]).expect("checked");
        config.tls_acme = vec!["relay.example.com".to_owned()];
        let moq = relay::moq_config(&config, Some(Arc::new(NoCert))).expect("moq config");
        assert!(moq.listen.tls.resolver.is_some());
        assert!(moq.listen.tls.generate.is_empty() && moq.listen.tls.cert.is_empty());
        assert!(moq.web.https.resolver.is_some());
        assert!(moq.web.https.cert.is_empty());
        assert_eq!(moq.web.https.listen, Some(config.bind));
        assert_eq!(moq.web.http.listen, None);
        #[cfg(feature = "acme")]
        assert_eq!(moq.web.https.handshake_alpn, [b"acme-tls/1".to_vec()]);
    }

    /// A flag on the command line replaces the file's value, a list included.
    #[test]
    fn the_command_line_overrides_the_file() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("relay.toml");
        std::fs::write(
            &path,
            "[auth]\nkey = \"file.jwk\"\nmax_session = \"12h\"\n[auth.public]\nsubscribe = [\"demo\", \"other\"]\n",
        )
        .expect("writes the file");
        let file = path.to_str().expect("a UTF-8 path");
        let config = parse_with_file(&[
            "--config",
            file,
            "--max-session",
            "1h",
            "--auth-public-subscribe",
            "live",
        ]);
        let unknown = std::fs::write(&path, "[auth]\nkeys = \"typo.jwk\"\n")
            .map(|()| parse_with_file(&["--config", file]));
        let conflict = std::fs::write(&path, "[auth]\nurl = \"https://auth.example\"\n")
            .map(|()| parse_with_file(&["--config", file, "--auth-public-subscribe", "anon"]));
        let config = config.expect("merged");
        assert_eq!(config.auth.max_session, Duration::from_secs(3600));
        assert_eq!(
            config.auth.public.subscribe,
            ["live".parse::<Prefix>().unwrap()]
        );
        assert_eq!(
            config.auth.key.as_deref(),
            Some(std::path::Path::new("file.jwk"))
        );
        assert!(config.config_file.is_none(), "merged once");
        let err = unknown.unwrap().expect_err("an unknown key");
        assert!(err.to_string().contains("keys"), "{err}");
        let err = conflict.unwrap().expect_err("a URL and public prefixes");
        assert!(matches!(err, Error::ConfigFile { .. }), "{err}");
    }
}
