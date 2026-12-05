//! Relay links: staying attached to a media relay.
//!
//! A relay link feeds what the media relay announces into the route table, tagged
//! [`Link::Upstream`], so a route from a media relay is never offered to another
//! link. moq-tokio has no iroh transport, so `iroh://` media relays are dialed
//! through the node's own endpoint by [`iroh_uplink`], which drives moq's
//! connect policy, [`Reconnect`], as moq-tokio does for the other schemes.
//!
//! The media relay a ticket names gets a [`TicketLink`] instead, which only
//! receives the ticket's broadcast, into an origin of its own.

use std::{
    pin::Pin,
    sync::{Arc, Weak},
    task::Poll,
    time::Duration,
};

use iroh::EndpointId;
use moq_net::{
    Path, Prefix, Reconnect, auth,
    auth::Token,
    origin::{self, Link},
    reconnect::{self, Action, Attempt, Verdict},
};
use moq_tokio::connection::Phase;
use n0_error::{AnyError, e};
use n0_future::{
    join_all,
    task::{AbortOnDropHandle, JoinSet},
};
use n0_watcher::Watchable;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span, warn};
use url::Url;

use crate::{
    Error, LinkId, Node,
    handshake::Hop,
    link::{self, LatestSample},
    node::{Shared, Tasks},
    route::TicketOrigin,
    state::{LinkEntry, LinkRole, served},
    transport,
};

/// The cost a relay link adds to every route through it.
///
/// Higher than a direct link's cost of one, so a direct route wins while it
/// exists.
const RELAY_COST: u64 = 10;

/// How to attach to a media relay.
///
/// Its `Debug` output and the link's logs show [`url`](Self::url) without its
/// query and fragment, which may hold a token.
#[derive(derive_more::Debug, Clone)]
#[non_exhaustive]
pub struct RelayConfig {
    /// The media relay to dial: `iroh://<endpoint-id>/<path>` or `https://host/<path>`.
    ///
    /// The path and query are the ones the session requests, such as a
    /// ticket the media relay pulls. A `jwt` in the query is the connection
    /// credential, ahead of [`tokens`](Self::tokens).
    #[debug("{}", redacted(url))]
    pub url: Url,
    /// The tokens the node presents to the media relay, the first as the connection credential.
    ///
    /// Every dial presents them, in the MoQ SETUP and as `?jwt=` in the URL,
    /// since the SETUP of moq-lite-06 has no token field. Replace them on a
    /// live link through [`RelayLink::tokens`], before the old ones expire.
    pub tokens: Vec<Token>,
    /// Whether the media relay's routes enter the node's route table.
    ///
    /// A node that only publishes through the media relay should turn this off.
    /// Either way the media relay is offered every publication whose audience is
    /// [`Granted`](crate::Audience::Granted), since a relay link's grant
    /// covers every path: publish to [`Peers`](crate::Audience::Peers) to
    /// keep a publication off it.
    pub consume: bool,
}

impl RelayConfig {
    /// Creates a config for the media relay at `url`, consuming what the media relay routes.
    #[must_use]
    pub fn new(url: Url) -> Self {
        Self {
            url,
            tokens: Vec::new(),
            consume: true,
        }
    }

    /// Returns this config with `consume` saying whether the media relay's routes enter the route table.
    ///
    /// See [`consume`](Self::consume).
    #[must_use]
    pub fn with_consume(mut self, consume: bool) -> Self {
        self.consume = consume;
        self
    }

    /// Creates a config for the media relay with endpoint id `relay`, dialed over iroh.
    #[must_use]
    pub fn iroh(relay: EndpointId) -> Self {
        let url = format!("iroh://{relay}/")
            .parse()
            .expect("an endpoint id is a valid URL host");
        Self::new(url)
    }

    /// Presents `token` as the connection credential.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::RelayConfig;
    ///
    /// let relay = iroh::SecretKey::generate().public();
    /// let token = "a.signed.jwt".parse().expect("not empty");
    /// let config = RelayConfig::iroh(relay).with_token(token);
    /// assert_eq!(config.tokens.len(), 1);
    /// ```
    #[must_use]
    pub fn with_token(mut self, token: Token) -> Self {
        self.tokens = vec![token];
        self
    }
}

/// The state of a relay link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelayStatus {
    /// Dialing for the first time.
    #[default]
    Connecting,
    /// A session with the media relay is up.
    Connected,
    /// The session dropped, and the link redials with backoff.
    Reconnecting,
    /// The relay refused the link's tokens, or closed its session over them.
    ///
    /// A relay that only renews a session sends a GOAWAY instead, which is
    /// no refusal. The link keeps redialing with backoff and the tokens set
    /// through [`RelayLink::tokens`], since the relay's keys may change.
    /// Only `iroh://` links report it. An `https://` link that the relay
    /// refuses stops redialing and ends [`Detached`](Self::Detached), since
    /// moq-tokio gives up on tokens the relay refused.
    Refused(Refusal),
    /// The link was detached, or the node shut down.
    Detached,
}

/// Why a relay refused a link, as [`RelayStatus::Refused`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// The relay does not admit the tokens, or a link without tokens.
    Unauthorized,
    /// A token expired. Set a fresh one through [`RelayLink::tokens`].
    Expired,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unauthorized => "it does not admit the token, or a link without one",
            Self::Expired => "the token expired",
        })
    }
}

impl Refusal {
    /// Returns the refusal a MoQ error from the relay stands for, if it is one.
    fn of(err: &moq_net::Error) -> Option<Self> {
        match err {
            moq_net::Error::Unauthorized
            | moq_net::Error::Session(moq_net::SessionError::Unauthorized) => {
                Some(Self::Unauthorized)
            }
            moq_net::Error::Expired | moq_net::Error::Session(moq_net::SessionError::Expired) => {
                Some(Self::Expired)
            }
            _ => None,
        }
    }
}

/// A media relay this node stays attached to.
///
/// Cheap to clone. The link stays until [`detach`](Self::detach) or the node's
/// shutdown. Dropping the handles leaves it in place.
///
/// # Examples
///
/// ```no_run
/// # async fn run(node: iroh_live_node::Node, relay: iroh::EndpointId)
/// # -> Result<(), iroh_live_node::Error> {
/// use iroh_live_node::{RelayConfig, RelayStatus};
/// use n0_watcher::Watcher;
///
/// let link = node.attach_relay(RelayConfig::iroh(relay))?;
/// let mut status = link.status();
/// while status.get() != RelayStatus::Connected {
///     status.updated().await.ok();
/// }
/// link.detach().await;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct RelayLink {
    inner: Arc<RelayInner>,
}

/// What every clone of a [`RelayLink`] shares.
#[derive(derive_more::Debug)]
struct RelayInner {
    link: LinkId,
    /// The relay's URL without its query and fragment, for logs.
    url: Url,
    status: Watchable<RelayStatus>,
    #[debug(skip)]
    tokens: auth::Tokens,
    #[debug(skip)]
    uplink: Uplink,
    #[debug(skip)]
    shared: Weak<Shared>,
    #[debug(skip)]
    tasks: Weak<Tasks>,
}

impl RelayLink {
    /// Returns the media relay's status, as it changes.
    #[must_use]
    pub fn status(&self) -> n0_watcher::Direct<RelayStatus> {
        self.inner.status.watch()
    }

    /// Returns this link's id, as [`ServingLink::id`](crate::ServingLink::id) names it.
    #[must_use]
    pub fn id(&self) -> LinkId {
        self.inner.link
    }

    /// Returns the tokens the link presents, seeded from [`RelayConfig::tokens`].
    ///
    /// [`Tokens::set`](auth::Tokens::set) replaces them for every later dial,
    /// and a media relay that refused the old ones is dialed again at once. Set new
    /// ones before the old ones expire.
    #[must_use]
    pub fn tokens(&self) -> auth::Tokens {
        self.inner.tokens.clone()
    }

    /// Detaches from the media relay.
    ///
    /// Closes the session, stops redialing and withdraws the media relay's routes.
    /// Idempotent. Cancellation safe: the link's task finishes the close.
    pub async fn detach(&self) {
        info!(url = %self.inner.url, "detaching relay");
        match &self.inner.uplink {
            Uplink::Tokio(connection) => {
                connection.abort(moq_net::Error::Cancel);
                closed(&connection.monitor()).await;
            }
            Uplink::Iroh { stop, .. } => stop.cancel(),
        }
        if let Some(tasks) = self.inner.tasks.upgrade()
            && let Some(relay) = tasks.remove_relay(self.inner.link)
        {
            // Let the task close its session before it is dropped, which
            // would abort it.
            relay.finish().await;
        }
        if let Some(shared) = self.inner.shared.upgrade() {
            shared
                .state
                .lock()
                .expect("poisoned")
                .remove_link(self.inner.link);
        }
        self.inner.status.set(RelayStatus::Detached).ok();
    }
}

/// A MoQ session over iroh that stays up, carrying origins the caller owns.
///
/// It runs the dial loop of an `iroh://` [`RelayLink`] without a [`Node`]:
/// it dials the endpoint its URL names, redials with backoff when the
/// session drops or the peer refuses it, and on a GOAWAY dials the
/// replacement while the drained session serves on. Each session runs the
/// [`moq_net::Client`] it was started with, which carries the origins, and
/// requests the URL's path. The routes the peer announces carry a hop
/// derived from its endpoint id, as a relay link's do.
///
/// Dropping it closes the session at once; [`close`](Self::close) lets the
/// session tell its peer first.
///
/// # Examples
///
/// ```no_run
/// # async fn run(endpoint: iroh::Endpoint, peer: iroh::EndpointId, origin: moq_net::origin::Producer)
/// # -> Result<(), iroh_live_node::Error> {
/// use iroh_live_node::IrohLink;
///
/// let client = moq_net::Client::new()
///     .with_publisher(origin.consume())
///     .with_subscriber(origin);
/// let url = format!("iroh://{peer}/").parse().expect("a valid URL");
/// let link = IrohLink::spawn(endpoint, url, client)?;
/// // ...
/// link.close().await;
/// # Ok(())
/// # }
/// ```
#[derive(derive_more::Debug)]
pub struct IrohLink {
    /// The URL without its query and fragment.
    url: Url,
    status: Watchable<RelayStatus>,
    stop: CancellationToken,
    #[debug(skip)]
    task: AbortOnDropHandle<()>,
}

impl IrohLink {
    /// Starts a link to the endpoint `url` names, `iroh://<endpoint-id>/<path>`, whose sessions run `client`.
    ///
    /// The link runs on a task of the current Tokio runtime, in the current
    /// tracing span, until it is closed or dropped.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidRelayUrl`] if `url` is not an `iroh://` URL
    /// whose host is an endpoint id.
    pub fn spawn(
        endpoint: iroh::Endpoint,
        url: Url,
        client: moq_net::Client,
    ) -> Result<Self, Error> {
        let peer = iroh_relay(&url)?.ok_or_else(|| invalid_url(&url, "not an iroh:// URL"))?;
        let client = client.with_peer_node(Hop::of(&peer).id());
        let status = Watchable::new(RelayStatus::Connecting);
        let stop = CancellationToken::new();
        let uplink = IrohUplink::new(endpoint, client, None, status.clone());
        let task = {
            let (url, stop, status) = (url.clone(), stop.clone(), status.clone());
            tokio::spawn(
                async move {
                    redial(uplink, &url, &auth::Tokens::new(Vec::new()), &stop).await;
                    status.set(RelayStatus::Detached).ok();
                }
                .instrument(tracing::Span::current()),
            )
        };
        Ok(Self {
            url: redacted(&url),
            status,
            stop,
            task: AbortOnDropHandle::new(task),
        })
    }

    /// Returns the link's status, which changes as its sessions come and go.
    #[must_use]
    pub fn status(&self) -> n0_watcher::Direct<RelayStatus> {
        self.status.watch()
    }

    /// Closes the link's sessions, and waits a few seconds at most for them to tell the peer.
    pub async fn close(self) {
        let Self {
            url, stop, task, ..
        } = self;
        stop.cancel();
        if tokio::time::timeout(crate::actor::SHUTDOWN_GRACE, task)
            .await
            .is_err()
        {
            warn!(%url, "the iroh link did not close in time, aborting it");
        }
    }
}

/// A receive-only link to the media relay a ticket names, for the subscription that reads the ticket.
///
/// The link offers the media relay none of the node's publications, and
/// brings in only the ticket's broadcast, into an origin of its own rather
/// than the node's route table. Dropping it stops the link, whose task then
/// closes the session and removes the link.
pub(crate) struct TicketLink {
    link: RelayLink,
    origin: TicketOrigin,
}

impl TicketLink {
    /// Returns the link's id.
    pub(crate) fn id(&self) -> LinkId {
        self.link.id()
    }

    /// Returns the link's status, as it changes.
    pub(crate) fn status(&self) -> n0_watcher::Direct<RelayStatus> {
        self.link.status()
    }

    /// Returns the origin the media relay's broadcast of the ticket enters.
    pub(crate) fn origin(&self) -> origin::Consumer {
        self.origin.consume()
    }
}

impl Drop for TicketLink {
    fn drop(&mut self) {
        if let Uplink::Iroh { stop, .. } = &self.link.inner.uplink {
            stop.cancel();
        }
    }
}

/// A relay link's task, and the status it reports.
pub(crate) struct RelayTask {
    task: AbortOnDropHandle<()>,
    status: Watchable<RelayStatus>,
}

impl Tasks {
    /// Keeps a relay link's task running until the link detaches.
    fn insert_relay(&self, link: LinkId, task: RelayTask) {
        let mut relays = self.relays.lock().expect("poisoned");
        // Drop the handles of links whose client gave up.
        relays.retain(|_, relay| !relay.task.is_finished());
        relays.insert(link, task);
    }

    /// Takes a relay link's task out, to be finished.
    fn remove_relay(&self, link: LinkId) -> Option<RelayTask> {
        self.relays.lock().expect("poisoned").remove(&link)
    }

    /// Aborts every relay link's task, reporting each detached.
    ///
    /// An aborted task never reaches its own report, so this makes it.
    pub(crate) fn detach_relays(&self) {
        let relays = std::mem::take(&mut *self.relays.lock().expect("poisoned"));
        for (_, relay) in relays {
            drop(relay.task);
            relay.status.set(RelayStatus::Detached).ok();
        }
    }

    /// Waits for every relay link's task to close its session.
    ///
    /// The node's shutdown token must be cancelled already.
    pub(crate) async fn shutdown_relays(&self) {
        let relays = std::mem::take(&mut *self.relays.lock().expect("poisoned"));
        join_all(relays.into_values().map(RelayTask::finish)).await;
    }
}

impl RelayTask {
    /// Waits for the task to end, then reports the link detached.
    ///
    /// Aborts the task if it outlives the shutdown grace.
    async fn finish(mut self) {
        if tokio::time::timeout(crate::actor::SHUTDOWN_GRACE, &mut self.task)
            .await
            .is_err()
        {
            warn!("relay task did not stop in time, aborting");
        }
        self.status.set(RelayStatus::Detached).ok();
    }
}

/// Attaches `node` to a media relay, for [`Node::attach_relay`].
pub(crate) fn attach(node: &Node, config: RelayConfig) -> Result<RelayLink, Error> {
    let table = &node.shared.table;
    let carries = Carries {
        role: LinkRole::Relay {
            consume: config.consume,
        },
        publisher: Some(served(table)),
        subscriber: config
            .consume
            .then(|| table.clone().with_link(Link::Upstream)),
    };
    attach_with(node, config, carries)
}

/// Attaches `node` to the media relay `relay` a ticket names, to read the broadcast at `name`.
///
/// The link requests `name` as its path and presents `token`. See [`TicketLink`].
pub(crate) fn attach_ticket(
    node: &Node,
    relay: EndpointId,
    name: &Path,
    token: Option<Token>,
) -> Result<TicketLink, Error> {
    let invalid = || {
        e!(Error::InvalidPath {
            path: name.to_string()
        })
    };
    let url = format!("iroh://{relay}/{name}")
        .parse()
        .map_err(|_| invalid())?;
    let prefix = name.as_str().parse::<Prefix>().map_err(|_| invalid())?;
    let mut config = RelayConfig::new(url);
    config.tokens = token.into_iter().collect();
    let origin = TicketOrigin::new(&node.shared, name)?;
    let carries = Carries {
        role: LinkRole::Ticket { prefix },
        publisher: None,
        subscriber: Some(origin.scoped()),
    };
    let link = attach_with(node, config, carries)?;
    Ok(TicketLink { link, origin })
}

/// What a relay link carries between the node and its media relay.
struct Carries {
    /// What the link is, which sets the grant moq enforces on its sessions.
    role: LinkRole,
    /// What the link offers the media relay, if anything.
    publisher: Option<origin::Consumer>,
    /// Where the media relay's announcements go, if anywhere.
    subscriber: Option<origin::Producer>,
}

/// Attaches `node` to the media relay `config` names, carrying what `carries` says.
fn attach_with(node: &Node, config: RelayConfig, carries: Carries) -> Result<RelayLink, Error> {
    let shared = &node.shared;
    if shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let iroh_relay = iroh_relay(&config.url)?;
    // A relay that declares a hop of its own is matched by kind instead.
    let hop = Hop::of(&iroh_relay.unwrap_or_else(|| iroh::SecretKey::generate().public()));
    let Carries {
        role,
        publisher,
        subscriber,
    } = carries;
    let url = redacted(&config.url);
    info!(%url, ?role, "attaching relay");
    let (uplink, tokens) = uplink(
        &config,
        &shared.shutdown,
        iroh_relay,
        &hop,
        publisher.clone(),
        subscriber.clone(),
    )?;
    let latest_sample = LatestSample::default();
    let link = register(
        shared,
        &uplink,
        LinkEntry {
            role,
            hop,
            auth: tokens.handle(),
            latest_sample: latest_sample.clone(),
        },
    )?;
    let status = Watchable::new(RelayStatus::Connecting);
    let task = spawn_uplink(
        &uplink,
        LinkParts {
            shared: shared.clone(),
            config,
            tokens: tokens.clone(),
            publisher,
            subscriber,
            link,
            latest_sample,
            status: status.clone(),
        },
    );
    node.tasks.insert_relay(
        link,
        RelayTask {
            task: AbortOnDropHandle::new(task),
            status: status.clone(),
        },
    );
    // A shutdown that ran between the check above and the insert found no
    // task to stop, so stop it here instead.
    if shared.shutdown.is_cancelled() {
        node.tasks.detach_relays();
        return Err(e!(Error::ShutDown));
    }
    Ok(RelayLink {
        inner: Arc::new(RelayInner {
            link,
            url,
            status,
            tokens,
            uplink,
            shared: Arc::downgrade(shared),
            tasks: Arc::downgrade(&node.tasks),
        }),
    })
}

/// Returns `url` without its user info, query and fragment, which may hold a credential, for logs.
fn redacted(url: &Url) -> Url {
    let mut url = url.clone();
    url.set_query(None);
    url.set_fragment(None);
    // Fails only for a URL that cannot have user info, which then has none.
    url.set_username("").ok();
    url.set_password(None).ok();
    url
}

/// Returns the error for `url`, which names no media relay this node can attach to.
///
/// The error holds the URL [`redacted`], since its text reaches logs.
fn invalid_url(url: &Url, reason: &'static str) -> Error {
    e!(Error::InvalidRelayUrl {
        url: Box::new(redacted(url)),
        reason,
    })
}

/// Returns the endpoint id an `iroh://` media relay URL names, or `None` for another scheme.
fn iroh_relay(url: &Url) -> Result<Option<EndpointId>, Error> {
    match url.scheme() {
        "iroh" => url
            .host_str()
            .and_then(|host| host.parse::<EndpointId>().ok())
            .map(Some)
            .ok_or_else(|| invalid_url(url, "the host is not an endpoint id")),
        "https" | "http" | "moqt" | "moql" => Ok(None),
        _ => Err(invalid_url(
            url,
            "unsupported scheme, use iroh:// or https://",
        )),
    }
}

/// Builds the uplink to a media relay, and the tokens its sessions present.
///
/// A moq-tokio connection starts dialing at once and keeps its own tokens
/// across redials. The tokens' handle is the authorization every session of
/// the link shares.
fn uplink(
    config: &RelayConfig,
    shutdown: &CancellationToken,
    iroh_relay: Option<EndpointId>,
    hop: &Hop,
    publisher: Option<origin::Consumer>,
    subscriber: Option<origin::Producer>,
) -> Result<(Uplink, auth::Tokens), Error> {
    if let Some(relay) = iroh_relay {
        // Stopped by a detach, and by the node's shutdown.
        let uplink = Uplink::Iroh {
            relay,
            stop: shutdown.child_token(),
        };
        return Ok((uplink, auth::Tokens::new(config.tokens.clone())));
    }
    // The client's TLS config reads the process default, and moq installs
    // rind there if nothing is installed. Install the selected backend first,
    // for a node whose endpoint was not bound through `MoqPreset`.
    crate::crypto_provider();
    let mut tokio_config = moq_tokio::client::Config::default();
    tokio_config.connect.tokens = config.tokens.clone();
    let mut client = tokio_config
        .init()
        .map_err(|err| {
            e!(Error::Relay {
                source: Arc::new(AnyError::from_std(err))
            })
        })?
        .with_peer_node(hop.id())
        .with_cost(RELAY_COST);
    if let Some(publisher) = publisher {
        client = client.with_publisher(publisher);
    }
    if let Some(subscriber) = subscriber {
        client = client.with_subscriber(subscriber);
    }
    let connection = client.connect(config.url.clone());
    let tokens = connection.tokens();
    Ok((Uplink::Tokio(Box::new(connection)), tokens))
}

/// Registers a relay link in the node's state, and returns its id.
///
/// Fails, and stops the uplink, if the node closed meanwhile.
fn register(shared: &Shared, uplink: &Uplink, entry: LinkEntry) -> Result<LinkId, Error> {
    let mut state = shared.state.lock().expect("poisoned");
    if state.closed {
        if let Uplink::Tokio(connection) = uplink {
            connection.abort(moq_net::Error::Cancel);
        }
        return Err(e!(Error::ShutDown));
    }
    let link = LinkId(state.next_id());
    state.add_link(link, entry);
    Ok(link)
}

/// What a relay link's uplink task owns.
struct LinkParts {
    shared: Arc<Shared>,
    config: RelayConfig,
    /// The tokens the link's sessions present, and the authorization they share.
    tokens: auth::Tokens,
    /// What the link offers the media relay, if anything.
    publisher: Option<origin::Consumer>,
    /// Where the media relay's announcements go, if the link consumes them.
    subscriber: Option<origin::Producer>,
    link: LinkId,
    latest_sample: LatestSample,
    status: Watchable<RelayStatus>,
}

/// Spawns the task that runs a relay link's uplink.
fn spawn_uplink(uplink: &Uplink, parts: LinkParts) -> tokio::task::JoinHandle<()> {
    let span = info_span!("relay", url = %redacted(&parts.config.url), link = %parts.link);
    match uplink {
        Uplink::Iroh { relay, stop } => {
            tokio::spawn(iroh_uplink(parts, *relay, stop.clone()).instrument(span))
        }
        Uplink::Tokio(connection) => {
            let run = tokio_uplink(
                parts.shared,
                moq_tokio::Connecting::clone(connection),
                parts.link,
                parts.latest_sample,
                parts.status,
            );
            tokio::spawn(run.instrument(span))
        }
    }
}

/// How a relay link reaches its media relay.
enum Uplink {
    /// A moq-tokio client connection, which redials itself once its first
    /// session is established.
    Tokio(Box<moq_tokio::Connecting>),
    /// An iroh dial loop to the media relay with endpoint id `relay`, stopped by cancelling `stop`.
    ///
    /// `stop` is a child of the node's shutdown token.
    Iroh {
        relay: EndpointId,
        stop: CancellationToken,
    },
}

/// The first pause before redialing a media relay.
const REDIAL_MIN: Duration = Duration::from_secs(1);

/// How long a session must last to reset the redial pause to [`REDIAL_MIN`].
const STABLE_SESSION: Duration = Duration::from_secs(10);

/// The longest pause between redials.
const REDIAL_MAX: Duration = Duration::from_secs(30);

/// Runs a moq-tokio relay link until its client gives up.
async fn tokio_uplink(
    shared: Arc<Shared>,
    connection: moq_tokio::Connecting,
    link: LinkId,
    latest_sample: LatestSample,
    status: Watchable<RelayStatus>,
) {
    let monitor = link::monitor_relay(connection.monitor(), latest_sample);
    let watch = connection.monitor();
    // Aborts the connection for every clone when the task ends, so a
    // `RelayLink` handle held past shutdown does not keep redialing.
    let _stop = StopOnDrop(connection);
    let _monitor = AbortOnDropHandle::new(tokio::spawn(monitor));
    let mut seen = watch.state();
    loop {
        match &seen.phase {
            Phase::Connected { .. } | Phase::Migrating { .. } => {
                if status.set(RelayStatus::Connected).is_ok() {
                    info!("relay connected");
                }
            }
            Phase::Disconnected { failure } => {
                if status.set(RelayStatus::Reconnecting).is_ok() {
                    warn!(error = ?failure, "relay session dropped, redialing");
                }
            }
            Phase::Connecting { failure } => debug!(error = ?failure, "relay connecting"),
            // A link that gave up, such as on a refused token, is worth a
            // warning. One stopped locally is not.
            Phase::Closed {
                failure: Some(failure),
            } => {
                warn!(error = ?failure, "relay link closed for good");
                break;
            }
            Phase::Closed { failure: None } => {
                debug!("relay link closed");
                break;
            }
        }
        let update = tokio::select! {
            // The connection aborts as the task ends.
            _ = shared.shutdown.cancelled() => break,
            update = watch.state_changed(seen.revision) => update,
        };
        match update {
            Ok(observation) => seen = observation,
            // A detach aborts the connection, which is no failure.
            Err(moq_tokio::Error::Stopped) => {
                debug!("relay link stopped");
                break;
            }
            Err(err) => {
                warn!(error = %err, "relay link ended");
                break;
            }
        }
    }
    status.set(RelayStatus::Detached).ok();
    shared.state.lock().expect("poisoned").remove_link(link);
}

/// Returns moq's connect policy for an iroh relay link.
///
/// The link redials forever with backoff from [`REDIAL_MIN`] to
/// [`REDIAL_MAX`]. A GOAWAY that names no new address redials the relay at
/// once while the drained session serves. A session drained before
/// [`STABLE_SESSION`] serves until the relay closes it, so a relay that
/// drains every session is not dialed in a loop.
fn policy_config() -> reconnect::Config {
    let mut config = reconnect::Config::default();
    config.backoff.initial = REDIAL_MIN;
    config.backoff.max = Some(REDIAL_MAX);
    config.backoff.healthy = STABLE_SESSION;
    config.restart = reconnect::Restart::Handoff;
    config
}

/// Runs an `iroh://` relay link until it is stopped, as [`redial`] does.
async fn iroh_uplink(parts: LinkParts, relay: EndpointId, stop: CancellationToken) {
    let LinkParts {
        shared,
        config,
        tokens,
        publisher,
        subscriber,
        link,
        latest_sample,
        status,
    } = parts;
    let mut client = moq_net::Client::new()
        .with_peer_node(Hop::of(&relay).id())
        .with_cost(RELAY_COST);
    if let Some(publisher) = publisher {
        client = client.with_publisher(publisher);
    }
    if let Some(subscriber) = subscriber {
        client = client.with_subscriber(subscriber);
    }
    let uplink = IrohUplink::new(
        shared.endpoint.clone(),
        client,
        Some(latest_sample),
        status.clone(),
    );
    redial(uplink, &config.url, &tokens, &stop).await;
    status.set(RelayStatus::Detached).ok();
    shared.state.lock().expect("poisoned").remove_link(link);
}

/// Drives an iroh link's dials until `stop` is cancelled.
///
/// moq's connect policy ends when its first walk reaches no session, and when
/// the peer refuses tokens that did not change since. This starts it again
/// after a pause instead, so the link stays up to a peer that is down when it
/// starts. The pause doubles up to [`REDIAL_MAX`], and resets when a run ends
/// a session that lasted [`STABLE_SESSION`] (see [`next_pause`]).
async fn redial(
    mut uplink: IrohUplink,
    url: &Url,
    tokens: &auth::Tokens,
    stop: &CancellationToken,
) {
    let status = uplink.status.clone();
    let mut pause = REDIAL_MIN;
    loop {
        let mut policy = Reconnect::new(policy_config(), vec![url.clone()], kio::clock::now())
            .expect("one target and a nonzero healthy threshold")
            .with_tokens(tokens.clone());
        let ended = tokio::select! {
            _ = stop.cancelled() => None,
            ended = uplink.run(&mut policy) => Some(ended),
        };
        let Some(ended) = ended else {
            uplink.close(&policy).await;
            break;
        };
        // The run's session is gone, so its last reading is too.
        uplink.offline();
        pause = next_pause(
            pause,
            uplink.established.take(),
            tokio::time::Instant::now(),
        );
        // Equal jitter, half the pause plus a random half, so relays that
        // dropped together do not redial together.
        let jittered = pause.mul_f64(jitter_factor());
        let refusal = match &ended {
            Ok(()) => {
                info!(pause = ?jittered, "relay link ended, starting over");
                None
            }
            Err(err) => {
                warn!(error = %err, pause = ?jittered, "relay link gave up, starting over");
                err.refusal()
            }
        };
        status
            .set(refusal.map_or(RelayStatus::Reconnecting, RelayStatus::Refused))
            .ok();
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep(jittered) => {}
        }
        pause = (pause * 2).min(REDIAL_MAX);
    }
    uplink.offline();
}

/// Why a dial or a session of an iroh relay link failed.
#[derive(Debug, Clone, derive_more::Display, derive_more::From)]
enum LinkFailure {
    /// The MoQ handshake failed, or the session closed with this error.
    Moq(moq_net::Error),
    /// moq's connect policy decided on a dial or a redirect.
    Policy(reconnect::Failure),
    /// The media relay could not be reached, or a redirect named no iroh relay.
    Dial(Error),
}

impl LinkFailure {
    /// Returns the refusal this failure stands for, if the relay refused the handshake.
    fn refusal(&self) -> Option<Refusal> {
        match self {
            Self::Moq(err) => Refusal::of(err),
            Self::Policy(_) | Self::Dial(_) => None,
        }
    }
}

/// A session with the media relay, as a dial hands it over.
struct Dialed {
    session: moq_net::Session,
    driver: moq_net::Driver,
    connection: iroh::endpoint::Connection,
}

/// A dial in flight, with the verdict on its failure.
type Dialing = Pin<Box<dyn Future<Output = Result<Dialed, (LinkFailure, Verdict)>> + Send>>;

/// What an iroh relay link keeps across the runs of its connect policy.
struct IrohUplink {
    endpoint: iroh::Endpoint,
    /// The client every dial starts from, before the policy adds the URL and tokens.
    client: moq_net::Client,
    /// Where the live session's network samples go, `None` for a link that is not sampled.
    latest_sample: Option<LatestSample>,
    sampler: link::SharedSampler,
    status: Watchable<RelayStatus>,
    /// Reads the live session into `latest_sample`.
    monitor: Option<AbortOnDropHandle<()>>,
    /// The drivers of the live session and of one draining after a GOAWAY.
    drivers: JoinSet<()>,
    /// When the current run of the policy last established a session.
    established: Option<tokio::time::Instant>,
}

impl IrohUplink {
    /// Creates the uplink that dials over `endpoint` with `client`, and reports to `status`.
    fn new(
        endpoint: iroh::Endpoint,
        client: moq_net::Client,
        latest_sample: Option<LatestSample>,
        status: Watchable<RelayStatus>,
    ) -> Self {
        Self {
            endpoint,
            client,
            latest_sample,
            sampler: link::SharedSampler::default(),
            status,
            monitor: None,
            drivers: JoinSet::new(),
            established: None,
        }
    }

    /// Drives `policy` until it ends, dialing each attempt it asks for.
    async fn run(&mut self, policy: &mut Reconnect<Url, LinkFailure>) -> Result<(), LinkFailure> {
        let mut dial: Option<Dialing> = None;
        let mut timer: Option<kio::clock::Sleep> = None;
        loop {
            let action = kio::wait(|waiter| {
                loop {
                    if let Some(pending) = dial.as_mut()
                        && let Poll::Ready(result) = waiter.poll_future(pending.as_mut())
                    {
                        dial = None;
                        match result {
                            Ok(dialed) => self.connected(policy, dialed),
                            Err((err, verdict)) => policy.failed(kio::clock::now(), err, verdict),
                        }
                    }
                    let at = match policy.poll(kio::clock::now(), waiter) {
                        Action::Wait(Some(at)) => at,
                        Action::Wait(None) => return Poll::Pending,
                        action => return Poll::Ready(action),
                    };
                    let sleep = timer.get_or_insert_with(|| kio::clock::sleep_until(at));
                    if sleep.deadline() != at {
                        sleep.reset(at);
                    }
                    if waiter.poll_future(Pin::new(sleep)).is_pending() {
                        return Poll::Pending;
                    }
                }
            })
            .await;
            match action {
                Action::Dial(attempt) => {
                    debug!("dialing the relay");
                    dial = Some(Box::pin(dial_relay(
                        self.endpoint.clone(),
                        self.client.clone(),
                        attempt,
                    )));
                }
                // The policy counted the timeout already. Dropping the dial cancels it.
                Action::Abandon => dial = None,
                // The relay accepted the session's credential, so a refusal is ruled out.
                Action::Established(_) => {
                    debug!("the relay accepted the session");
                    self.established = Some(tokio::time::Instant::now());
                    self.status.set(RelayStatus::Connected).ok();
                }
                Action::Migrating => info!("the relay sent a GOAWAY, migrating"),
                Action::Retired => debug!("the drained relay session ended"),
                Action::Offline(err) => {
                    let refusal = err.as_ref().and_then(LinkFailure::refusal);
                    match (&err, refusal) {
                        (Some(err), Some(_)) => {
                            warn!(error = %err, "the relay closed the session for its tokens, redialing");
                        }
                        (Some(err), None) => {
                            warn!(error = %err, "relay session dropped, redialing")
                        }
                        (None, _) => warn!("relay session dropped, redialing"),
                    }
                    self.offline();
                    let status = refusal.map_or(RelayStatus::Reconnecting, RelayStatus::Refused);
                    self.status.set(status).ok();
                }
                Action::Retrying(err) => {
                    let status = match err.refusal() {
                        Some(refusal) => {
                            warn!(error = %err, "the relay refused the link's tokens, redialing");
                            RelayStatus::Refused(refusal)
                        }
                        None => {
                            warn!(error = %err, "relay dial failed, redialing");
                            RelayStatus::Reconnecting
                        }
                    };
                    self.status.set(status).ok();
                }
                // Only a link that reports a fallback transport is asked to probe.
                Action::Probe(_) | Action::Wait(_) => {}
                Action::Done(result) => return result,
            }
        }
    }

    /// Hands `dialed` to the policy, and starts its driver and its monitor.
    fn connected(&mut self, policy: &mut Reconnect<Url, LinkFailure>, dialed: Dialed) {
        let Dialed {
            session,
            driver,
            connection,
        } = dialed;
        info!("relay connected");
        while self.drivers.try_join_next().is_some() {}
        self.drivers.spawn(async move {
            moq_net::time::run(driver).await;
        });
        // A new session is a new path, even if QUIC numbers it alike.
        self.sampler.lock().expect("poisoned").new_session();
        self.monitor = self.latest_sample.clone().map(|latest_sample| {
            AbortOnDropHandle::new(tokio::spawn(link::monitor_direct(
                session.clone(),
                connection,
                latest_sample,
                self.sampler.clone(),
            )))
        });
        policy.connected(kio::clock::now(), session);
    }

    /// Stops reading the session that ended, and clears its last reading.
    fn offline(&mut self) {
        // The monitor must not overwrite the cleared reading.
        self.monitor = None;
        if let Some(latest_sample) = &self.latest_sample {
            let generation = self.sampler.lock().expect("poisoned").path_generation();
            latest_sample.clear(generation);
        }
    }

    /// Closes the live session and one draining after a GOAWAY, letting each finish.
    async fn close(&self, policy: &Reconnect<Url, LinkFailure>) {
        let sessions = policy
            .session()
            .into_iter()
            .chain(policy.predecessor().map(|(session, _)| session))
            .cloned();
        // An error only says the session was gone already.
        join_all(sessions.map(|session| async move { session.close().await.ok() })).await;
    }
}

/// Dials the media relay `attempt` names and completes the MoQ handshake.
async fn dial_relay(
    endpoint: iroh::Endpoint,
    client: moq_net::Client,
    attempt: Attempt<Url>,
) -> Result<Dialed, (LinkFailure, Verdict)> {
    let unusable = |err: Error| (LinkFailure::Dial(err), Verdict::Unusable);
    let relay = iroh_relay(attempt.target())
        .map_err(unusable)?
        .ok_or_else(|| {
            unusable(invalid_url(
                attempt.target(),
                "a GOAWAY moved an iroh link to another scheme",
            ))
        })?;
    let transport = transport::Transport::connect(&endpoint, relay)
        .await
        .map_err(|err| (LinkFailure::Dial(err.into()), Verdict::Retry))?;
    let connection = transport.connection().clone();
    let (session, driver) = attempt
        .client(&client)
        .connect(kio::clock::now(), transport)
        .await
        .map_err(|err| {
            let verdict = handshake_verdict(&err);
            (LinkFailure::Moq(err), verdict)
        })?;
    Ok(Dialed {
        session,
        driver,
        connection,
    })
}

/// Judges a failed MoQ handshake the way moq-tokio judges its own dials.
///
/// An auth rejection, refused or expired, is the relay's answer for every
/// address, so it settles the walk. Every other failure is a failed dial
/// that the walk retries.
fn handshake_verdict(err: &moq_net::Error) -> Verdict {
    match Refusal::of(err) {
        Some(_) => Verdict::Settled,
        None => Verdict::Retry,
    }
}

/// Returns the pause before the next run, after a run that waited `pause` before it.
///
/// Resets to [`REDIAL_MIN`] only when the run's last session, established at
/// `established`, lasted [`STABLE_SESSION`] by `now`. A relay that accepts
/// each session and drops it at once, such as with a GOAWAY whose redirect
/// the policy refuses, so still meets a growing pause.
fn next_pause(
    pause: Duration,
    established: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> Duration {
    match established {
        Some(at) if now.saturating_duration_since(at) >= STABLE_SESSION => REDIAL_MIN,
        _ => pause,
    }
}

/// Returns a factor in `[0.5, 1)` from the clock, random enough to spread redials.
fn jitter_factor() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    0.5 + f64::from(nanos % 1_000_000) / 2_000_000.0
}

/// Waits until a moq-tokio connection's loop has stopped.
///
/// A stopped monitor means the loop is gone as well.
async fn closed(monitor: &moq_tokio::connection::Monitor) {
    let mut state = monitor.state();
    while !matches!(state.phase, Phase::Closed { .. }) {
        match monitor.state_changed(state.revision).await {
            Ok(next) => state = next,
            Err(_) => break,
        }
    }
}

/// A guard that aborts a moq-tokio connection when dropped.
struct StopOnDrop(moq_tokio::Connecting);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.abort(moq_net::Error::Cancel);
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    #[test]
    fn iroh_config_names_the_endpoint_id() {
        let id = SecretKey::generate().public();
        let config = RelayConfig::iroh(id);
        assert_eq!(config.url.scheme(), "iroh");
        assert_eq!(config.url.host_str(), Some(id.to_string().as_str()));
    }

    #[test]
    fn an_iroh_url_names_its_relay_by_endpoint_id() {
        let id = SecretKey::generate().public();
        let url: Url = format!("iroh://{id}/live").parse().expect("url");
        assert_eq!(iroh_relay(&url).expect("valid"), Some(id));
        for other in [
            "https://relay.example/",
            "http://relay.example/",
            "moqt://relay.example/",
        ] {
            let url: Url = other.parse().expect("url");
            assert_eq!(iroh_relay(&url).expect(other), None, "{other}");
        }
    }

    #[test]
    fn a_relay_url_is_logged_without_its_credentials() {
        let id = SecretKey::generate().public();
        let url: Url = format!("iroh://{id}/live?jwt=secret.token#jwt=other.secret")
            .parse()
            .expect("url");
        assert_eq!(redacted(&url).as_str(), format!("iroh://{id}/live"));
        let url: Url = "https://user:secret@relay.example/live?jwt=secret"
            .parse()
            .expect("url");
        assert_eq!(redacted(&url).as_str(), "https://relay.example/live");
        for url in [
            "ftp://user:secret@relay.example/?jwt=secret",
            "iroh://relay.example/?jwt=secret",
        ] {
            let url: Url = url.parse().expect("url");
            let err = iroh_relay(&url).expect_err("an invalid relay URL");
            assert!(!err.to_string().contains("secret"), "{err}");
        }
        let config = RelayConfig::new(url);
        let debug = format!("{config:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(debug.contains("/live"), "{debug}");
    }

    #[test]
    fn an_iroh_url_without_an_endpoint_id_is_invalid() {
        let url: Url = "iroh://relay.example/".parse().expect("url");
        let err = iroh_relay(&url).expect_err("no endpoint id");
        assert!(
            matches!(err, Error::InvalidRelayUrl { reason, .. } if reason.contains("endpoint id")),
            "{err:#}"
        );
    }

    #[test]
    fn an_unsupported_scheme_is_invalid() {
        let url: Url = "ftp://relay.example/".parse().expect("url");
        let err = iroh_relay(&url).expect_err("unsupported");
        assert!(
            matches!(err, Error::InvalidRelayUrl { reason, .. } if reason.contains("scheme")),
            "{err:#}"
        );
    }

    #[test]
    fn a_refused_or_expired_token_settles_the_walk() {
        for err in [
            moq_net::Error::Unauthorized,
            moq_net::Error::Expired,
            moq_net::Error::Session(moq_net::SessionError::Unauthorized),
            moq_net::Error::Session(moq_net::SessionError::Expired),
        ] {
            assert_eq!(handshake_verdict(&err), Verdict::Settled, "{err}");
        }
        assert_eq!(
            handshake_verdict(&moq_net::Error::ProtocolViolation),
            Verdict::Retry
        );
        assert_eq!(
            LinkFailure::Moq(moq_net::Error::Expired).refusal(),
            Some(Refusal::Expired)
        );
        assert_eq!(
            LinkFailure::Moq(moq_net::Error::Unauthorized).refusal(),
            Some(Refusal::Unauthorized)
        );
        assert_eq!(LinkFailure::Moq(moq_net::Error::Timeout).refusal(), None);
    }

    #[test]
    fn only_a_session_that_lasted_resets_the_redial_pause() {
        let now = tokio::time::Instant::now() + STABLE_SESSION * 2;
        let grown = REDIAL_MIN * 8;
        assert_eq!(next_pause(grown, None, now), grown);
        assert_eq!(
            next_pause(grown, Some(now - Duration::from_millis(50)), now),
            grown,
            "a session dropped at once reset the pause"
        );
        assert_eq!(
            next_pause(grown, Some(now - STABLE_SESSION), now),
            REDIAL_MIN
        );
    }

    #[test]
    fn the_iroh_policy_redials_forever_and_hands_off_after_a_goaway() {
        let config = policy_config();
        assert_eq!(config.backoff.timeout, None, "gives up after a while");
        assert_eq!(config.backoff.initial, REDIAL_MIN);
        assert_eq!(config.backoff.max, Some(REDIAL_MAX));
        assert_eq!(config.backoff.healthy, STABLE_SESSION);
        assert_eq!(config.restart, reconnect::Restart::Handoff);
        assert!(!config.once);
    }
}
