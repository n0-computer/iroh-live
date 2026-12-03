//! A media relay that serves iroh-live broadcasts to browsers.
//!
//! Browsers connect over WebTransport, iroh clients over iroh. What each
//! session may read and publish depends on the relay's access mode.
//!
//! An *open* relay, the default, verifies no tokens. Every session reads
//! every broadcast. An iroh client publishes only at its own paths, the
//! paths that name its endpoint id ([`relay_policy`]), and a browser only
//! under `anon/`. Use it on your own machine or a trusted network.
//!
//! Any `--auth-*` or `--rcan-*` flag makes the relay *private*. A session with
//! a valid token gets what the token grants, for at most `--max-session`. A
//! session without a token gets the `--auth-public*` prefixes, or is refused.
//! A token that does not verify is refused, never narrowed to the public area.
//! Browsers present JWTs, checked with `--auth-key` or by an `--auth-url`
//! server. iroh clients present a JWT or an rcan chain from a
//! `--rcan-principal`, see [`IrohTokens`]. A chain is bound to the client's
//! endpoint id, while a JWT works for whoever holds it.
//!
//! A session that names a broadcast ticket gets it pulled, see [`pull`]. That
//! makes the relay dial an endpoint the client chose, so pulling is a right of
//! its own: a chain needs `read` and `use` on the ticket's path, and a JWT
//! pulls only with `--auth-key-pulls`. `--open-pulls` lets any session that
//! may read the path pull. Pulls are capped and rate limited ([`pull::Limits`]).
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

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use axum::response::IntoResponse;
use clap::{ArgMatches, Args, FromArgMatches, parser::ValueSource};
use include_dir::{Dir, include_dir};
use iroh::protocol::Router;
use iroh_live_node::BroadcastTicket;
use moq_auth::{KeySet, lease, serve};
use moq_ext_access::policy::Chain;
use moq_net::Prefix;
use moq_relay::auth::Admissions;
use n0_error::{AnyError, e};
use n0_future::task::{AbortOnDropHandle, JoinSet};
use serde::Deserialize;
use tracing::{debug, info, warn};

mod access;
mod error;
mod iroh_sessions;
mod keys;
pub mod pull;
mod relay;
mod revoked;
mod tokens;

use self::access::BrowserPolicy;
pub use self::{
    access::{Access, AccessMode},
    error::Error,
    iroh_sessions::{ANON, browser_grant, relay_policy},
    relay::{Relay, ShutdownTrigger, bind_endpoint},
    tokens::{IrohTokens, RcanPrincipal},
};

/// The bundled web viewer, embedded at build time.
static WEB_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web/dist");

/// Configuration for the media relay server, as clap arguments.
///
/// Any `--auth-*` or `--rcan-*` flag makes the relay private, see the crate
/// docs. Start from [`Config::default`], which holds the command line's
/// defaults, to build one in code.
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
    /// Defaults to the --bind address, over TCP.
    #[arg(long)]
    pub http_bind: Option<SocketAddr>,

    /// Who may connect, and with which tokens.
    #[command(flatten)]
    pub auth: AuthConfig,

    /// Lets every session the relay admits to read a ticket's path pull it.
    ///
    /// A pull makes the relay dial an endpoint the client chose. Without this
    /// flag only a token that grants pulling may do that. With it, on an open
    /// relay anyone may. Meant for local and development use.
    #[arg(long)]
    pub open_pulls: bool,

    /// Bounds the pulls the media relay holds and starts.
    ///
    /// Defaults to [`pull::Limits::default`].
    #[arg(skip)]
    #[serde(skip)]
    pub pull_limits: pull::Limits,

    /// The access mode, or `None` to infer it from the other settings.
    ///
    /// A relay without auth settings that gets a custom iroh policy needs
    /// it, see [`Access::set_iroh_policy`]. A private mode set here admits
    /// nobody until that policy does.
    #[arg(skip)]
    #[serde(skip)]
    pub access: Option<AccessMode>,
}

/// The relay's auth settings: the `--auth-*`, `--rcan-*` and token flags, or the `[auth]` table of a config file.
///
/// In the file each key is a field's name, so `--auth-key-pulls` is
/// `key_pulls`. The `--auth-public*` flags go in an `[auth.public]` table
/// and the `--rcan-*` flags in `[auth.rcan]`.
#[derive(Args, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct AuthConfig {
    /// Verifies JWTs with the keys in this file, and makes the relay private.
    ///
    /// The file holds a JWK or a JWK set, as `moq auth` writes them. A JWT is
    /// a bearer token, so prefer --rcan-principal chains for iroh clients.
    /// The relay reads the file again when it changes: live iroh sessions see
    /// the change within a second, browser sessions when their token or
    /// --max-session expires.
    #[arg(id = "auth_key", long = "auth-key", value_name = "PATH")]
    pub key: Option<PathBuf>,

    /// Lets a JWT that reads a ticket's path make the relay pull the ticket.
    ///
    /// A JWT's claims cannot tell reading from pulling, so without this flag
    /// JWTs never pull. rcan chains need the `use` verb instead.
    #[arg(id = "auth_key_pulls", long = "auth-key-pulls", requires = "auth_key")]
    pub key_pulls: bool,

    /// Asks this auth server about every browser session, as moq-relay does, and makes the relay private.
    ///
    /// The server decides browsers only. iroh clients present tokens that
    /// --auth-key or --rcan-principal verify, and are refused without them.
    #[arg(
        id = "auth_url",
        long = "auth-url",
        value_name = "URL",
        conflicts_with_all = ["auth_public", "auth_public_publish", "auth_public_subscribe"]
    )]
    pub url: Option<url::Url>,

    /// Lets iroh clients with a verified token also publish at their own paths, and makes the relay private.
    ///
    /// Applies to JWTs and to principals at the relay root. Without it, a
    /// token grants exactly what it states.
    #[arg(id = "auth_own_paths", long = "auth-own-paths")]
    pub own_paths: bool,

    /// What sessions without a token may do.
    #[command(flatten)]
    pub public: PublicArea,

    /// The rcan capability chains the relay accepts.
    #[command(flatten)]
    pub rcan: RcanConfig,

    /// Refuses tokens that stay valid for longer than this, JWTs and rcan chains alike.
    ///
    /// Measured from when the token is presented. It bounds a leaked token,
    /// since the relay can revoke a JWT only by its key.
    #[arg(long, value_name = "DURATION", default_value = "30d", value_parser = humantime::parse_duration)]
    #[serde(deserialize_with = "duration")]
    pub max_token_lifetime: Duration,

    /// Bounds how long a session admitted with a token lasts.
    ///
    /// At this bound the relay sends a GOAWAY, and an iroh client dials a new
    /// session with the same token.
    #[arg(long, value_name = "DURATION", default_value = "24h", value_parser = humantime::parse_duration)]
    #[serde(deserialize_with = "duration")]
    pub max_session: Duration,

    /// Accepts tokens that never expire: JWTs without `exp`, and chains with a link that never expires.
    ///
    /// Refused by default, since --max-session is then the only bound on a
    /// leaked token.
    #[arg(long)]
    pub allow_unexpiring_tokens: bool,
}

/// What sessions without a token may do: the `--auth-public*` flags, or the `[auth.public]` table.
///
/// Any of them makes the relay private. A prefix covers its path and every
/// path beneath it, and `""` covers every path. Wildcards are refused. A
/// publish prefix may not reach `live/<id>/...` or `rooms/<id>/...`, whose
/// paths name an iroh publisher.
#[derive(Args, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct PublicArea {
    /// Lets sessions without a token publish and subscribe under these prefixes, and makes the relay private.
    ///
    /// A prefix covers its path and every path beneath it, and `""` covers
    /// every path. Wildcards are refused. A publish prefix may not reach
    /// `live/<id>/...` or `rooms/<id>/...`, whose paths name an iroh publisher.
    #[arg(
        id = "auth_public",
        long = "auth-public",
        value_name = "PREFIX",
        value_delimiter = ','
    )]
    pub publish_and_subscribe: Vec<Prefix>,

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

    /// Lets iroh clients without a token publish at their own paths, and makes the relay private.
    ///
    /// Their own paths are `live/<id>/...` and `rooms/<id>/...`. Anyone can
    /// make a new endpoint id, so this lets anyone publish.
    #[arg(id = "auth_public_own_paths", long = "auth-public-own-paths")]
    pub own_paths: bool,
}

impl PublicArea {
    /// Reports whether any prefix is public, to publish or to subscribe.
    fn has_prefixes(&self) -> bool {
        !(self.publish_and_subscribe.is_empty()
            && self.publish.is_empty()
            && self.subscribe.is_empty())
    }
}

/// The rcan capability chains the relay accepts: the `--rcan-*` flags, or the `[auth.rcan]` table.
#[derive(Args, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct RcanConfig {
    /// Accepts rcan capability chains that this key issued, from iroh clients, and makes the relay private.
    ///
    /// `KEY` is the principal's key as `irl key` prints it, and `ROOT` an
    /// optional literal path that limits what its chains grant. Repeatable.
    /// A chain grants the moq path `P` as the resource `<mount>/P/`: `read`
    /// subscribes, `write` publishes, and `read` with `use` pulls.
    #[arg(
        id = "rcan_principal",
        long = "rcan-principal",
        value_name = "KEY[@ROOT]"
    )]
    pub principals: Vec<RcanPrincipal>,

    /// The first segment of the resources in rcan chains.
    ///
    /// Two relays that trust the same principal under different mounts
    /// accept different chains.
    #[arg(id = "rcan_mount", long = "rcan-mount", value_name = "NAME", default_value = moq_ext_access::policy::DEFAULT_MOUNT)]
    pub mount: String,

    /// Refuses rcan capability chains that hold a link this file lists.
    ///
    /// One link per line, as `irl rcan revoke` prints it, and `#` comments.
    /// The relay reads it every second and closes the sessions it now refuses.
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
    /// Returns the config of an empty command line: an open relay on port 4443.
    fn default() -> Self {
        from_empty_command_line()
    }
}

impl Default for AuthConfig {
    /// Returns the settings of an empty command line, which make the relay open.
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
    /// Returns a config that accepts no chains, under the default mount.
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
    "auth_key" => auth.key,
    "auth_key_pulls" => auth.key_pulls,
    "auth_url" => auth.url,
    "auth_own_paths" => auth.own_paths,
    "auth_public" => auth.public.publish_and_subscribe,
    "auth_public_publish" => auth.public.publish,
    "auth_public_subscribe" => auth.public.subscribe,
    "auth_public_own_paths" => auth.public.own_paths,
    "rcan_principal" => auth.rcan.principals,
    "rcan_mount" => auth.rcan.mount,
    "rcan_revoked" => auth.rcan.revoked,
    "max_token_lifetime" => auth.max_token_lifetime,
    "max_session" => auth.max_session,
    "allow_unexpiring_tokens" => auth.allow_unexpiring_tokens,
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
        let file: Self = toml::from_str(&text).map_err(|err| file_error(err.to_string()))?;
        self.take_file_settings(file, matches);
        if self.auth.url.is_some() && self.auth.public.has_prefixes() {
            return Err(file_error(
                "auth.url takes no public prefixes, as on the command line".to_owned(),
            ));
        }
        Ok(self)
    }
}

/// Parses a duration as `--max-session` does, such as `12h`.
fn duration<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    let text = String::deserialize(deserializer)?;
    humantime::parse_duration(&text).map_err(serde::de::Error::custom)
}

impl Config {
    /// Refuses a config whose file was not merged, or whose access settings contradict each other.
    fn check(&self) -> Result<(), Error> {
        if let Some(path) = &self.config_file {
            return Err(e!(Error::ConfigFile {
                path: path.clone(),
                message: "not read yet; call Config::merge_file with the command line first"
                    .to_owned(),
            }));
        }
        self.checked_access()?;
        Ok(())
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
/// Fails with [`Error::AccessConfig`] if the access settings contradict each
/// other, before it binds anything, and as [`bind_endpoint`] and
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
    for line in access.summary() {
        println!("{line}");
    }
    info!(access = ?access.mode(), summary = %access.summary().join("\n"), "access");
    for warning in access.warnings() {
        warn!("{warning}");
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
/// `policy` decides each session: on an open relay every session gets
/// [`browser_grant`], and on a private one moq-auth's reference policy
/// decides with the relay's keys and public prefixes. The same admissions
/// cover WebTransport sessions and moq-relay's HTTP routes, `/announced` and
/// `/fetch`, so both get the same rules.
///
/// A session whose path names a ticket reads the ticket's broadcast at that
/// name, and is decided at the broadcast's path, so its token must reach that
/// path. With `pulls` set it holds a pull of the broadcast while it runs, if
/// the pulls let it, as [`Pulls::with_open_pulls`](pull::Pulls::with_open_pulls) says, and their
/// [`Limits`](pull::Limits) have room. A session that reads the ticket's path
/// but may not pull reads what the publisher pushed there.
pub(crate) async fn admit(mut admissions: Admissions, pulls: pull::Pulls, policy: BrowserPolicy) {
    let mut held = JoinSet::new();
    loop {
        let admission = tokio::select! {
            admission = admissions.next() => match admission {
                Some(admission) => admission,
                None => break,
            },
            Some(_) = held.join_next(), if !held.is_empty() => continue,
        };
        let name = iroh_sessions::requested_name(&admission.request.path);
        let ticket = name
            .as_deref()
            .and_then(|name| name.parse::<BroadcastTicket>().ok());
        if ticket
            .as_ref()
            .is_some_and(|ticket| ticket.token().is_some())
        {
            info!("refusing a browser session whose path is a ticket with a token");
            admission.refuse(moq_relay::auth::Error::Forbidden(
                e!(Error::TokenInPath).to_string(),
            ));
            continue;
        }
        // A ticket's session reads the ticket's broadcast at its root, so it
        // is decided where that broadcast lives.
        let decided_at = ticket.as_ref().map(|ticket| format!("/{}", ticket.path()));
        let grant = browser_session_grant(&admission, &policy, decided_at.as_deref()).await;
        let mut grant = match grant {
            Ok(grant) => grant,
            Err(err) => {
                info!(path = %admission.request.path, error = %err, "refusing a browser session");
                admission.refuse(err);
                continue;
            }
        };
        let Some((ticket, name)) = ticket.zip(name) else {
            debug!(path = %admission.request.path, "admitting a session");
            admission.grant(lease::Consumer::fixed(grant));
            continue;
        };
        // Whether the session may read the ticket's broadcast, which is the
        // grant's root since it was decided at the broadcast's path.
        let reads_ticket = grant.subscribe.path.matches("");
        // The session's root is the ticket it dialed, so this mounts the
        // broadcast at that name.
        grant
            .mounts
            .insert(String::new(), ticket.path().to_string());
        debug!(path = %admission.request.path, "admitting a ticket's session");
        // An attached admission verifies a token for a session already held.
        if admission.attached() {
            admission.grant(lease::Consumer::fixed(grant));
            continue;
        }
        let request = &admission.request;
        let pull = match may_pull(&pulls, &policy, reads_ticket, request, &ticket).await {
            Ok(()) => pulls.start(pull::Client::from_addr(request.remote), &name, &ticket),
            Err(err) => Err(err),
        };
        let pull = match pull {
            Ok(pull) => hold_pull(pull, name),
            // A reader without the pull right reads what the publisher pushed.
            Err(err @ Error::PullDenied { .. }) if reads_ticket => {
                debug!(path = %request.path, error = %err, "serving the ticket's path without a pull");
                admission.grant(lease::Consumer::fixed(grant));
                continue;
            }
            Err(err) => {
                info!(path = %request.path, error = %err, "refusing a browser session's pull");
                admission.refuse(moq_relay::auth::Error::Forbidden(err.to_string()));
                continue;
            }
        };
        // The lease ends with the session, and the pull's claim with it.
        let (lease, consumer) = lease::Producer::new(grant);
        admission.grant(consumer);
        held.spawn(async move {
            let _pull = pull;
            lease.closed().await;
        });
    }
}

/// Checks that a browser session may pull `ticket`.
///
/// With [open pulls](pull::Pulls::with_open_pulls) reading the path is
/// enough. Without them the token alone, without the public prefixes, must
/// grant reading it.
async fn may_pull(
    pulls: &pull::Pulls,
    policy: &BrowserPolicy,
    reads_ticket: bool,
    request: &moq_auth::Request,
    ticket: &BroadcastTicket,
) -> Result<(), Error> {
    let denied = || {
        e!(Error::PullDenied {
            path: ticket.path().clone()
        })
    };
    if pulls.open_pulls() {
        return if reads_ticket { Ok(()) } else { Err(denied()) };
    }
    let tokens = policy.tokens.as_ref().ok_or_else(denied)?;
    let mut at_ticket = request.clone();
    at_ticket.path = format!("/{}", ticket.path());
    // The grant is rooted at the ticket's path, so the broadcast is its root.
    match tokens.decide(&at_ticket).await {
        Ok(grant) if grant.subscribe.path.matches("") => Ok(()),
        _ => Err(denied()),
    }
}

/// Returns the grant of a browser session, as `policy` decides it.
///
/// The session is decided at `path` if set, else at the path it dialed. An
/// attached admission is decided on the credential it presented in band.
async fn browser_session_grant(
    admission: &moq_relay::auth::Admission,
    policy: &BrowserPolicy,
    path: Option<&str>,
) -> Result<moq_auth::Grant, moq_relay::auth::Error> {
    let request = &admission.request;
    let forbidden = |reason: String| moq_relay::auth::Error::Forbidden(reason);
    let Some(reference) = &policy.reference else {
        return browser_grant(path.unwrap_or(&request.path))
            .map_err(|err| forbidden(err.to_string()));
    };
    let mut request = request.clone();
    if let Some(path) = path {
        path.clone_into(&mut request.path);
    }
    if let Some(token) = request
        .event
        .auth()
        .map(str::to_owned)
        .filter(|_| admission.attached())
    {
        request.token = Some(moq_auth::Token {
            kind: moq_auth::Token::OUT_OF_BAND,
            value: token.into_bytes(),
        });
        request.query = None;
    }
    let token = presented_token(&request);
    if token.as_deref().is_some_and(Chain::is_chain) {
        return Err(forbidden(
            "rcan chains are for iroh clients; a browser presents a JWT".to_owned(),
        ));
    }
    let mut grant = reference
        .decide(&request)
        .await
        .map_err(|denial| forbidden(denial.to_string()))?;
    if token.is_none() {
        return Ok(grant);
    }
    if grant.expires.is_none() && !policy.allow_unexpiring {
        return Err(forbidden(
            "the token never expires, which this relay refuses without --allow-unexpiring-tokens"
                .to_owned(),
        ));
    }
    if let (Some(expires), Some(max)) = (grant.expires, policy.max_lifetime) {
        tokens::check_lifetime(expires.into(), max).map_err(forbidden)?;
    }
    // A bound past the clock's range is no bound.
    let latest = policy
        .max_session
        .and_then(|bound| std::time::SystemTime::now().checked_add(bound));
    if let Some(latest) = latest {
        let expires = grant
            .expires
            .map(std::time::SystemTime::from)
            .map_or(latest, |expires| expires.min(latest));
        grant.expires = Some(
            expires
                .try_into()
                .map_err(|_| forbidden("the session's expiry is out of range".to_owned()))?,
        );
    }
    Ok(grant)
}

/// Returns the token a browser session presents: in its SETUP, else as `?jwt=` in its URL.
fn presented_token(request: &moq_auth::Request) -> Option<String> {
    if let Some(token) = &request.token {
        return String::from_utf8(token.value.clone()).ok();
    }
    let query = request.query.as_deref()?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, value)| key == "jwt" && !value.is_empty())
        .map(|(_, value)| value.into_owned())
}

/// Loads the JWT keys from a file that holds a JWK set or a single JWK.
///
/// Returns the keys, and the file as moq-auth's policy reads it again when it changes.
fn load_keys(path: &std::path::Path) -> Result<(KeySet, serve::Keys), Error> {
    if let Ok(keys) = KeySet::from_file(path) {
        return Ok((keys, serve::Keys::Set(path.to_owned())));
    }
    let key = moq_auth::Key::from_file(path).map_err(|source| {
        e!(Error::Keys {
            path: path.to_owned(),
            source: Arc::new(source),
        })
    })?;
    let keys = KeySet {
        keys: vec![Arc::new(key)],
    };
    Ok((keys, serve::Keys::File(path.to_owned())))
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
        assert!(config.auth.key.is_none() && config.auth.public.publish_and_subscribe.is_empty());
        let config = parse(&["--auth-key", "keys.jwk"]).expect("a key");
        assert_eq!(
            config.auth.key.as_deref(),
            Some(std::path::Path::new("keys.jwk"))
        );
        let config = parse(&["--auth-public", "anon,demo"]).expect("prefixes");
        assert_eq!(config.auth.public.publish_and_subscribe.len(), 2);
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
        assert!(config.auth.key.is_none() && config.access.is_none());
        assert_eq!(
            config.auth.max_session,
            parse(&[]).unwrap().auth.max_session
        );
    }

    #[test]
    fn a_key_and_another_auth_source_combine_but_a_url_and_prefixes_conflict() {
        parse(&["--auth-key", "k", "--auth-url", "https://auth.example"]).expect("key and url");
        parse(&["--auth-key", "k", "--auth-public", "anon"]).expect("key and prefixes");
        assert!(
            parse(&[
                "--auth-url",
                "https://auth.example",
                "--auth-public",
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

    /// The example in the docs parses, so it stays in sync with the settings.
    #[test]
    fn the_documented_config_file_parses() {
        let team = SecretKey::from_bytes(&[3; 32]).public();
        let text = documented_config().replace("TEAM_KEY", &team.to_string());
        let config: Config = toml::from_str(&text).expect("the example parses");
        assert!(config.auth.key.is_some() && config.auth.key_pulls);
        assert_eq!(config.auth.rcan.principals, [RcanPrincipal::new(team)]);
        assert!(config.auth.rcan.revoked.is_some() && config.auth.own_paths);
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

    /// A flag on the command line replaces the file's value, a list included.
    #[test]
    fn the_command_line_overrides_the_file() {
        let path = scratch();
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
            .map(|()| parse_with_file(&["--config", file, "--auth-public", "anon"]));
        std::fs::remove_file(&path).ok();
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

    /// Returns a path in the temp dir that nothing else uses.
    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!(
            "iroh-live-relay-keys-{}",
            SecretKey::generate().public()
        ))
    }

    fn generated() -> moq_auth::Key {
        moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("a key")
    }

    #[test]
    fn a_missing_key_file_is_a_keys_error() {
        let path = scratch();
        let Err(err) = load_keys(&path) else {
            panic!("a missing file loaded");
        };
        assert!(
            matches!(&err, Error::Keys { path: named, .. } if *named == path),
            "{err:#}"
        );
    }

    #[test]
    fn a_file_that_holds_no_key_is_a_keys_error() {
        let path = scratch();
        std::fs::write(&path, b"nowhere near a key").expect("writes the scratch file");
        let result = load_keys(&path);
        std::fs::remove_file(&path).expect("removes the scratch file");
        let Err(err) = result else {
            panic!("a file without a key loaded");
        };
        assert!(matches!(err, Error::Keys { .. }), "{err:#}");
    }

    #[test]
    fn a_single_key_and_a_key_set_both_load() {
        let path = scratch();
        let key = generated();
        key.to_file(&path).expect("writes the key");
        let single = load_keys(&path);
        let set = KeySet {
            keys: vec![Arc::new(generated()), Arc::new(generated())],
        };
        set.to_file(&path).expect("writes the set");
        let both = load_keys(&path);
        std::fs::remove_file(&path).expect("removes the scratch file");
        let (single, source) = single.expect("one key");
        assert_eq!(single.keys.len(), 1);
        assert!(matches!(source, serve::Keys::File(named) if named == path));
        let (both, source) = both.expect("a set");
        assert_eq!(both.keys.len(), 2);
        assert!(matches!(source, serve::Keys::Set(named) if named == path));
    }
}
