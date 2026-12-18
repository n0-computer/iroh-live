//! Relay links: staying attached to a media relay.
//!
//! A relay link feeds what the media relay announces into the route table, tagged
//! [`Link::Upstream`], so a route from a media relay is never offered to another
//! link. A node attaches to media relays over iroh only: [`iroh_uplink`] dials
//! the media relay through the node's own endpoint and drives moq's connect
//! policy, [`Reconnect`].

use std::{
    pin::Pin,
    sync::{Arc, Weak},
    task::Poll,
    time::Duration,
};

use iroh::EndpointId;
use moq_net::{
    Prefix, Prefixes, Reconnect, SessionError, auth,
    auth::Token,
    origin::{self, Link},
    reconnect::{self, Action, Attempt, Verdict},
};
use n0_error::e;
use n0_future::{
    join_all,
    task::{AbortOnDropHandle, JoinSet},
};
use n0_watcher::Watchable;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span, warn};
use url::Url;

use crate::{
    Error, LinkId, Node, PeerArea,
    handshake::node_id,
    link::{self, LatestSample},
    node::{Shared, Tasks},
    state::{LinkEntry, LinkState, served},
    transport,
};

/// The cost a relay link adds to every route through it.
///
/// Higher than a direct link's cost of one, so a direct route wins while it
/// exists.
const RELAY_COST: u64 = 10;

/// Which way media flows over a media relay link.
///
/// A media relay forwards the broadcasts of many publishers, and nothing
/// tells the node who published one. The node's cut, which keeps each peer
/// to its spots such as `live/<peer>/...` (see [`PeerAreas`](crate::PeerAreas)),
/// applies to direct sessions only. So the node trusts a media relay it
/// reads from only for the prefixes named with
/// [`MediaRelayConfig::with_trusted_prefix`], and for `live` while it
/// declares `live/{peer}`: a route the media relay announces at
/// `live/<peer>/cam` then reads as that peer's broadcast. In the other
/// ungrouped peer areas and reserved prefixes, the media relay's
/// announcements never enter the route table. Trust a media relay for a peer
/// area only if it declares that area too, as iroh-live-relay declares
/// `live/{peer}`, and for a prefix outside peer areas only if you trust whoever
/// its grants let publish there. A plain moq-relay cuts no grant, and only
/// [`Via::Direct`](crate::Via::Direct) proves who published a broadcast.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MediaRelayMode {
    /// Offers the media relay this node's publications, and reads what it announces.
    ///
    /// The media relay is offered every publication whose audience is
    /// [`Granted`](crate::Audience::Granted), since a media relay link's grant
    /// covers every path. Publish to [`Peers`](crate::Audience::Peers) to keep
    /// a publication off it.
    #[default]
    PublishAndRead,
    /// Offers the media relay this node's publications, and reads nothing from it.
    ///
    /// For a node that only publishes through the media relay. Its routes stay
    /// out of the route table, and the media relay may publish nothing into
    /// the node.
    PublishOnly,
    /// Reads what the media relay announces, and offers it nothing.
    ///
    /// The media relay is offered no publication, not even one for a peer
    /// group it is trusted under.
    ReadOnly,
}

impl MediaRelayMode {
    /// Returns whether the node offers the media relay its publications.
    pub fn publishes(self) -> bool {
        matches!(self, Self::PublishAndRead | Self::PublishOnly)
    }

    /// Returns whether the media relay's routes enter the node's route table.
    pub fn reads(self) -> bool {
        matches!(self, Self::PublishAndRead | Self::ReadOnly)
    }
}

/// How to attach to a media relay.
///
/// Its `Debug` output and the link's logs show the media relay's URL without
/// its query and fragment, which may hold a token.
#[derive(derive_more::Debug, Clone)]
#[non_exhaustive]
pub struct MediaRelayConfig {
    /// The media relay to dial, set by [`new`](Self::new).
    #[debug("{}", redacted(url))]
    pub(crate) url: Url,
    /// The tokens the node presents, set by [`with_token`](Self::with_token).
    pub(crate) tokens: Vec<Token>,
    /// Which way media flows over the link, set by [`with_mode`](Self::with_mode).
    pub(crate) mode: MediaRelayMode,
    /// The prefixes the node trusts the media relay for, set by [`with_trusted_prefix`](Self::with_trusted_prefix).
    pub(crate) trusted: Prefixes,
}

impl MediaRelayConfig {
    /// Creates a config for the media relay at `url`, which publishes to it and reads from it.
    ///
    /// Attaching fails with [`Error::InvalidRelayUrl`] for any scheme but
    /// `iroh://<endpoint-id>/<path>`.
    ///
    /// The path and query are the ones the session requests, such as a
    /// ticket the media relay pulls. A `jwt` in the query is the connection
    /// credential, ahead of the tokens [`with_token`](Self::with_token) adds.
    /// The path does not narrow what a token grants: a token for every path,
    /// dialed at `/rooms/abc`, grants every path. Narrow the token instead.
    #[must_use]
    pub fn new(url: Url) -> Self {
        Self {
            url,
            tokens: Vec::new(),
            mode: MediaRelayMode::default(),
            trusted: Prefixes::new(),
        }
    }

    /// Returns this config with the link in `mode`, [`PublishAndRead`](MediaRelayMode::PublishAndRead) by default.
    ///
    /// See [`MediaRelayMode`] for what reading from a media relay trusts it with.
    #[must_use]
    pub fn with_mode(mut self, mode: MediaRelayMode) -> Self {
        self.mode = mode;
        self
    }

    /// Returns this config with the media relay trusted to decide who publishes beneath `prefix`.
    ///
    /// A link is trusted for `live` by default while the node declares
    /// `live/{peer}`, and for nothing else. Beneath a trusted prefix, the
    /// media relay:
    ///
    /// - serves reads that name a publisher, such as a ticket's, with
    ///   [`Via::Any`](crate::Via::Any) and [`Via::Relays`](crate::Via::Relays),
    ///   if the [mode](Self::with_mode) reads from it. Inside a peer area it
    ///   serves such a read only in a spot, and where a peer group lives only
    ///   in a current member's. In a reserved prefix and at the prefix of a
    ///   peer area per group, such as `rooms`, it serves none, since no peer
    ///   publishes there.
    /// - is offered this node's publications for a peer group whose root lies
    ///   there, and forwards them to the peers it admits, if the mode
    ///   publishes to it.
    ///
    /// Trust a media relay for a peer area only if it declares that area too,
    /// such as `iroh-live-relay --peer-area 'studio/a/{peer}'`, and for a
    /// prefix outside peer areas only if you trust whoever its grants let
    /// publish there. The node cannot check either. A grant to publish in a
    /// group's peer area for an unidentified client, such as a browser with
    /// a bearer token, keeps nothing there on iroh-live-relay, which leaves
    /// such a client no spot.
    ///
    /// [`Node::attach_relay`] refuses a prefix above a declaration's prefix,
    /// such as `studio` beside `studio/a/{peer}`, and one inside an ungrouped
    /// peer area or a reserved prefix, such as `live/<id>`.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::MediaRelayConfig;
    ///
    /// let relay = iroh::SecretKey::generate().public();
    /// // Trusted with the room at rooms/abc and with live, and no other.
    /// let config = MediaRelayConfig::iroh(relay).with_trusted_prefix("rooms/abc".parse()?);
    /// # drop(config);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn with_trusted_prefix(mut self, prefix: Prefix) -> Self {
        self.trusted.insert(prefix);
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

    /// Returns this config with `token` added to the tokens the node presents to the media relay.
    ///
    /// The first token added is the connection credential, presented in the
    /// MoQ SETUP of every dial. Replace the tokens on a live link through
    /// [`MediaRelayLink::tokens`], before the old ones expire.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::MediaRelayConfig;
    ///
    /// let relay = iroh::SecretKey::generate().public();
    /// let config = MediaRelayConfig::iroh(relay)
    ///     .with_token("a.signed.jwt".parse().expect("not empty"))
    ///     .with_token("another.signed.jwt".parse().expect("not empty"));
    /// # drop(config);
    /// ```
    #[must_use]
    pub fn with_token(mut self, token: Token) -> Self {
        self.tokens.push(token);
        self
    }
}

/// The state of a media relay link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MediaRelayStatus {
    /// Dialing for the first time.
    #[default]
    Connecting,
    /// A session with the media relay is up.
    Connected,
    /// The session dropped, and the link redials with backoff.
    Reconnecting,
    /// The media relay refused the link's tokens, or closed its session over them.
    ///
    /// A media relay that only renews a session sends a GOAWAY instead, which is
    /// no refusal. The link keeps redialing with backoff and the tokens set
    /// through [`MediaRelayLink::tokens`], since the media relay's keys may change.
    Refused(Refusal),
    /// The link was detached, or the node shut down.
    Detached,
}

/// Why a media relay refused a link, as [`MediaRelayStatus::Refused`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// The media relay does not admit the tokens, or a link without tokens.
    Unauthorized,
    /// A token expired. Set a fresh one through [`MediaRelayLink::tokens`].
    Expired,
}

impl Refusal {
    /// Returns the refusal a MoQ error from the relay stands for, if it is one.
    fn of(err: &moq_net::Error) -> Option<Self> {
        match err {
            moq_net::Error::Stream(moq_net::StreamError::Unauthorized)
            | moq_net::Error::Session(SessionError::Unauthorized) => Some(Self::Unauthorized),
            moq_net::Error::Expired | moq_net::Error::Session(SessionError::Expired) => {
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
/// use iroh_live_node::{MediaRelayConfig, MediaRelayStatus};
/// use n0_watcher::Watcher;
///
/// let link = node.attach_relay(MediaRelayConfig::iroh(relay))?;
/// let mut status = link.status();
/// while status.get() != MediaRelayStatus::Connected {
///     status.updated().await.ok();
/// }
/// link.detach().await;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct MediaRelayLink {
    inner: Arc<RelayInner>,
}

/// What every clone of a [`MediaRelayLink`] shares.
#[derive(derive_more::Debug)]
struct RelayInner {
    link: LinkId,
    /// The relay's URL without its query and fragment, for logs.
    url: Url,
    status: Watchable<MediaRelayStatus>,
    #[debug(skip)]
    tokens: auth::Tokens,
    /// Stops the link's task when cancelled.
    #[debug(skip)]
    stop: CancellationToken,
    #[debug(skip)]
    shared: Weak<Shared>,
    #[debug(skip)]
    tasks: Weak<Tasks>,
}

impl MediaRelayLink {
    /// Returns the media relay's status, as it changes.
    #[must_use]
    pub fn status(&self) -> n0_watcher::Direct<MediaRelayStatus> {
        self.inner.status.watch()
    }

    /// Returns this link's id, as [`ServingLink::id`](crate::ServingLink::id) names it.
    #[must_use]
    pub fn id(&self) -> LinkId {
        self.inner.link
    }

    /// Returns the tokens the link presents, seeded from [`MediaRelayConfig::with_token`].
    ///
    /// [`Tokens::set`](auth::Tokens::set) replaces them for every later dial
    /// and redials at once after a refusal. Set new ones before the old ones
    /// expire, so the reconnect iroh-live-relay asks for at expiry presents
    /// them without a refusal.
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
        self.inner.stop.cancel();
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
        self.inner.status.set(MediaRelayStatus::Detached).ok();
    }
}

/// A relay link's task, and the status it reports.
pub(crate) struct RelayTask {
    task: AbortOnDropHandle<()>,
    status: Watchable<MediaRelayStatus>,
}

impl Tasks {
    /// Keeps a relay link's task running until the link detaches.
    fn insert_relay(&self, link: LinkId, task: RelayTask) {
        let mut relays = self.relays.lock().expect("poisoned");
        // Drop the handles of links whose task ended.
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
            relay.status.set(MediaRelayStatus::Detached).ok();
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
        self.status.set(MediaRelayStatus::Detached).ok();
    }
}

/// Attaches `node` to a media relay, for [`Node::attach_relay`].
pub(crate) fn attach(node: &Node, config: MediaRelayConfig) -> Result<MediaRelayLink, Error> {
    let shared = &node.shared;
    if shared.shutdown.is_cancelled() {
        return Err(e!(Error::ShutDown));
    }
    let relay = iroh_relay(&config.url)?;
    let hop = node_id(&relay);
    // Checked before the default joins, which would cover a prefix inside `live`.
    for prefix in config.trusted.iter() {
        shared.areas.check_trust(prefix)?;
    }
    let mut trusted = config.trusted.clone();
    if shared.areas.declares(&PeerArea::default()) {
        trusted.insert(PeerArea::default().prefix().clone());
    }
    let excluded: Prefixes = shared.areas.exclusions(&trusted).into_iter().collect();
    // The table root is empty, so a declared prefix is always a valid scope.
    let subscriber = config.mode.reads().then(|| {
        let subscriber = shared.table.clone().with_link(Link::Upstream);
        excluded.iter().fold(subscriber, |subscriber, prefix| {
            subscriber
                .exclude(prefix.as_str())
                .expect("a declared prefix is a valid path")
        })
    });
    let stop = CancellationToken::new();
    // The grant every session of the link shares.
    let tokens = auth::Tokens::new(config.tokens.clone());
    let latest_sample = LatestSample::default();
    let link = register(
        shared,
        LinkEntry {
            role: LinkState::Relay {
                mode: config.mode,
                trusted: trusted.clone(),
                excluded,
                session: None,
            },
            hop,
            auth: tokens.handle(),
            latest_sample: latest_sample.clone(),
        },
    )?;
    let url = redacted(&config.url);
    info!(%url, mode = ?config.mode, ?trusted, "attaching relay");
    let status = Watchable::new(MediaRelayStatus::Connecting);
    let span = info_span!("relay", %url, %link);
    let parts = LinkParts {
        shared: shared.clone(),
        config,
        tokens: tokens.clone(),
        subscriber,
        link,
        latest_sample,
        status: status.clone(),
    };
    let task = tokio::spawn(iroh_uplink(parts, relay, stop.clone()).instrument(span));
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
    Ok(MediaRelayLink {
        inner: Arc::new(RelayInner {
            link,
            url,
            status,
            tokens,
            stop,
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

/// Returns the endpoint id an `iroh://` media relay URL names.
///
/// Fails for any other scheme, since a node attaches to media relays over
/// iroh only.
fn iroh_relay(url: &Url) -> Result<EndpointId, Error> {
    match url.scheme() {
        "iroh" => url
            .host_str()
            .and_then(|host| host.parse::<EndpointId>().ok())
            .ok_or_else(|| invalid_url(url, "the host is not an endpoint id")),
        _ => Err(invalid_url(
            url,
            "unsupported scheme, a node attaches to media relays over iroh only: use iroh://<endpoint-id>",
        )),
    }
}

/// Registers a relay link in the node's state, and returns its id.
///
/// Fails if the node closed meanwhile.
fn register(shared: &Shared, entry: LinkEntry) -> Result<LinkId, Error> {
    let mut state = shared.state.lock().expect("poisoned");
    if state.closed {
        return Err(e!(Error::ShutDown));
    }
    let link = LinkId(state.next_id());
    state.add_link(link, entry);
    Ok(link)
}

/// What a relay link's uplink task owns.
struct LinkParts {
    shared: Arc<Shared>,
    config: MediaRelayConfig,
    /// The tokens the link's sessions present, and the grant they share.
    tokens: auth::Tokens,
    /// Where the media relay's announcements go, if the link consumes them.
    subscriber: Option<origin::Producer>,
    link: LinkId,
    latest_sample: LatestSample,
    status: Watchable<MediaRelayStatus>,
}

/// The first pause before redialing a media relay.
const REDIAL_MIN: Duration = Duration::from_secs(1);

/// How long a session must last to reset the redial pause to [`REDIAL_MIN`].
const STABLE_SESSION: Duration = Duration::from_secs(10);

/// The longest pause between redials.
const REDIAL_MAX: Duration = Duration::from_secs(30);

/// Returns moq's connect policy for an iroh relay link.
///
/// The link redials forever with backoff from [`REDIAL_MIN`] to
/// [`REDIAL_MAX`]. A GOAWAY that names no new address redials the relay
/// while the drained session serves, with the link's current tokens. The
/// relay sends one when a token expires or a session reaches its longest
/// allowed life, however young the session is, so the redial never waits for
/// the relay to close the drained session. A session drained before
/// [`STABLE_SESSION`] counts as a failed attempt, so a relay that drains
/// every session is redialed with growing backoff, not in a loop.
fn policy_config() -> reconnect::Config {
    let mut config = reconnect::Config::default();
    config.backoff.initial = REDIAL_MIN;
    config.backoff.max = Some(REDIAL_MAX);
    config.backoff.healthy = STABLE_SESSION;
    config.restart = reconnect::Restart::Redial;
    config
}

/// Runs an `iroh://` relay link until it is stopped.
///
/// moq's connect policy ends when its first walk reaches no session, and when
/// the media relay refuses tokens that did not change since. This starts it again
/// after a pause instead, so the link stays attached to a media relay that is down
/// at attach time. The pause doubles up to [`REDIAL_MAX`], and resets when a
/// run ends a session that lasted [`STABLE_SESSION`] (see [`next_pause`]).
async fn iroh_uplink(parts: LinkParts, relay: EndpointId, stop: CancellationToken) {
    let LinkParts {
        shared,
        config,
        tokens,
        subscriber,
        link,
        latest_sample,
        status,
    } = parts;
    let mut client = moq_net::Client::new()
        .with_publisher(served(&shared.table, Link::Upstream))
        .with_peer_node(node_id(&relay))
        // Without an older version on offer, the token rides the SETUP alone.
        .with_versions(transport::versions())
        .with_cost(RELAY_COST);
    if let Some(subscriber) = subscriber {
        client = client.with_subscriber(subscriber);
    }
    let mut uplink = IrohUplink {
        shared: shared.clone(),
        link,
        endpoint: shared.endpoint.clone(),
        client,
        latest_sample,
        sampler: link::SharedSampler::default(),
        status: status.clone(),
        monitor: None,
        drivers: JoinSet::new(),
        established: None,
    };
    let mut pause = REDIAL_MIN;
    loop {
        let mut policy =
            Reconnect::new(policy_config(), vec![config.url.clone()], kio::clock::now())
                .expect("one target and a nonzero healthy threshold")
                .with_tokens(tokens.clone());
        let ended = tokio::select! {
            _ = stop.cancelled() => None,
            _ = shared.shutdown.cancelled() => None,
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
            .set(refusal.map_or(MediaRelayStatus::Reconnecting, MediaRelayStatus::Refused))
            .ok();
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = shared.shutdown.cancelled() => break,
            _ = tokio::time::sleep(jittered) => {}
        }
        pause = (pause * 2).min(REDIAL_MAX);
    }
    uplink.offline();
    status.set(MediaRelayStatus::Detached).ok();
    shared.state.lock().expect("poisoned").remove_link(link);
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
    shared: Arc<Shared>,
    link: LinkId,
    endpoint: iroh::Endpoint,
    /// The client every dial starts from, before the policy adds the URL and tokens.
    client: moq_net::Client,
    latest_sample: LatestSample,
    sampler: link::SharedSampler,
    status: Watchable<MediaRelayStatus>,
    /// Reads the live session into `latest_sample`.
    monitor: Option<AbortOnDropHandle<()>>,
    /// The drivers of the live session and of one draining after a GOAWAY.
    drivers: JoinSet<()>,
    /// When the current run of the policy last established a session.
    established: Option<tokio::time::Instant>,
}

impl IrohUplink {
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
                    self.status.set(MediaRelayStatus::Connected).ok();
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
                    let status =
                        refusal.map_or(MediaRelayStatus::Reconnecting, MediaRelayStatus::Refused);
                    self.status.set(status).ok();
                }
                Action::Retrying(err) => {
                    let status = match err.refusal() {
                        Some(refusal) => {
                            warn!(error = %err, "the relay refused the link's tokens, redialing");
                            MediaRelayStatus::Refused(refusal)
                        }
                        None => {
                            warn!(error = %err, "relay dial failed, redialing");
                            MediaRelayStatus::Reconnecting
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
            moq_net::clock::run(driver).await;
        });
        // A new session is a new path, even if QUIC numbers it alike.
        self.sampler.lock().expect("poisoned").new_session();
        self.monitor = Some(AbortOnDropHandle::new(tokio::spawn(link::monitor_direct(
            session.clone(),
            connection,
            self.latest_sample.clone(),
            self.sampler.clone(),
        ))));
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .set_relay_session(self.link, Some(session.clone()));
        policy.connected(kio::clock::now(), session);
    }

    /// Stops reading the session that ended, and clears its last reading.
    fn offline(&mut self) {
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .set_relay_session(self.link, None);
        // The monitor must not overwrite the cleared reading.
        self.monitor = None;
        let generation = self.sampler.lock().expect("poisoned").path_generation();
        self.latest_sample.clear(generation);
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
    let target = attempt.target();
    // A GOAWAY may name a URL of another scheme, which a node cannot dial.
    if target.scheme() != "iroh" {
        return Err(unusable(invalid_url(
            target,
            "the media relay redirected the link to a URL the node cannot follow",
        )));
    }
    let relay = iroh_relay(target).map_err(unusable)?;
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

/// Judges a failed MoQ handshake for moq's connect policy.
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
/// `established`, lasted [`STABLE_SESSION`] by `now`, so a relay that drops
/// every session at once still meets a growing pause.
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

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    #[test]
    fn iroh_config_names_the_endpoint_id() {
        let id = SecretKey::generate().public();
        let config = MediaRelayConfig::iroh(id);
        assert_eq!(config.url.scheme(), "iroh");
        assert_eq!(config.url.host_str(), Some(id.to_string().as_str()));
    }

    #[test]
    fn an_iroh_url_names_its_relay_by_endpoint_id() {
        let id = SecretKey::generate().public();
        let url: Url = format!("iroh://{id}/live").parse().expect("url");
        assert_eq!(iroh_relay(&url).expect("valid"), id);
    }

    #[test]
    fn a_url_relay_is_refused() {
        for other in [
            "https://relay.example/",
            "http://relay.example/",
            "moqt://relay.example/",
            "moql://relay.example/",
            "ftp://relay.example/",
        ] {
            let url: Url = other.parse().expect("url");
            let err = iroh_relay(&url).expect_err(other);
            assert!(
                matches!(&err, Error::InvalidRelayUrl { reason, .. }
                    if reason.contains("scheme") && reason.contains("over iroh only")),
                "{err:#}"
            );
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
            "https://user:secret@relay.example/?jwt=secret",
            "iroh://relay.example/?jwt=secret",
        ] {
            let url: Url = url.parse().expect("url");
            let err = iroh_relay(&url).expect_err("an invalid relay URL");
            assert!(!err.to_string().contains("secret"), "{err}");
        }
        let config = MediaRelayConfig::new(url);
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
    fn a_refused_or_expired_token_settles_the_walk() {
        for err in [
            moq_net::Error::Stream(moq_net::StreamError::Unauthorized),
            moq_net::Error::Expired,
            moq_net::Error::Session(SessionError::Unauthorized),
            moq_net::Error::Session(SessionError::Expired),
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
            LinkFailure::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)).refusal(),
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
    fn the_iroh_policy_redials_forever_and_at_once_after_a_goaway() {
        let config = policy_config();
        assert_eq!(config.backoff.timeout, None, "gives up after a while");
        assert_eq!(config.backoff.initial, REDIAL_MIN);
        assert_eq!(config.backoff.max, Some(REDIAL_MAX));
        assert_eq!(config.backoff.healthy, STABLE_SESSION);
        assert_eq!(config.restart, reconnect::Restart::Redial);
        assert!(!config.once);
    }
}
