//! The follower's side: an actor that measures round trips to the time reference.

use std::{sync::Arc, time::Duration};

use iroh::{
    Endpoint, EndpointAddr,
    endpoint::{Connection, PathId},
};
use n0_error::e;
use n0_future::{StreamExt, task::AbortOnDropHandle};
use tokio::sync::watch;
use tracing::debug;

use crate::{
    clock::SharedClock,
    error::ClockError,
    time::{LocalClock, SystemClock},
    wire::{ALPN, Reply, Request},
};

/// How often a follower asks the reference for its time, by default.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(250);

/// How long [`ClockFollower::connect`] waits for the first answer.
const FIRST_ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the actor waits before it dials the reference again.
const REDIAL_DELAY: Duration = Duration::from_secs(1);

/// The settings of a [`ClockFollower`].
#[derive(Debug, Clone)]
pub struct FollowerConfig {
    interval: Duration,
    local: Arc<dyn LocalClock>,
}

impl Default for FollowerConfig {
    fn default() -> Self {
        Self {
            interval: DEFAULT_INTERVAL,
            local: Arc::new(SystemClock::new()),
        }
    }
}

impl FollowerConfig {
    /// Sets how often the follower asks the reference for its time.
    #[must_use]
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Sets the local clock the follower measures against, [`SystemClock`] by default.
    #[must_use]
    pub fn with_local_clock(mut self, local: impl LocalClock) -> Self {
        self.local = Arc::new(local);
        self
    }
}

/// A follower of a time reference: keeps a [`SharedClock`] on the reference's time.
///
/// An actor asks the reference for its time every interval, over QUIC
/// datagrams on [`ALPN`]. It starts the filter over when the connection's
/// selected path changes, and dials again when the connection drops. The
/// clock keeps its last offset meanwhile. Dropping the follower stops the
/// actor, and its clock runs on at that offset.
#[derive(Debug)]
pub struct ClockFollower {
    clock: SharedClock,
    _actor: AbortOnDropHandle<()>,
}

impl ClockFollower {
    /// Connects to the time reference at `reference` and waits for its first answer.
    ///
    /// # Errors
    ///
    /// If the reference cannot be dialed, or does not answer within five seconds.
    pub async fn connect(
        endpoint: Endpoint,
        reference: impl Into<EndpointAddr>,
        config: FollowerConfig,
    ) -> Result<Self, ClockError> {
        let reference = reference.into();
        let connection = endpoint
            .connect(reference.clone(), ALPN)
            .await
            .map_err(|source| e!(ClockError::Connect { source }))?;
        if connection.max_datagram_size().is_none() {
            return Err(e!(ClockError::NoDatagrams));
        }
        let clock = SharedClock::follower_on(config.local);
        let (answered, mut first) = watch::channel(false);
        let actor = Actor {
            endpoint,
            reference,
            clock: clock.clone(),
            interval: config.interval,
            answered,
        };
        let actor = AbortOnDropHandle::new(tokio::spawn(actor.run(connection)));
        tokio::time::timeout(FIRST_ANSWER_TIMEOUT, first.wait_for(|answered| *answered))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| e!(ClockError::NoAnswer))?;
        Ok(Self {
            clock,
            _actor: actor,
        })
    }

    /// Returns the clock this follower keeps on the reference's time.
    #[must_use]
    pub fn clock(&self) -> &SharedClock {
        &self.clock
    }
}

/// The task behind a [`ClockFollower`].
struct Actor {
    endpoint: Endpoint,
    reference: EndpointAddr,
    clock: SharedClock,
    interval: Duration,
    /// Set once the first answer is in.
    answered: watch::Sender<bool>,
}

impl Actor {
    async fn run(self, mut connection: Connection) {
        loop {
            self.follow(&connection).await;
            self.clock.restart();
            connection = self.redial().await;
        }
    }

    async fn redial(&self) -> Connection {
        loop {
            tokio::time::sleep(REDIAL_DELAY).await;
            match self.endpoint.connect(self.reference.clone(), ALPN).await {
                Ok(connection) => return connection,
                Err(err) => debug!(%err, "failed to dial the time reference again"),
            }
        }
    }

    /// Measures round trips on `connection` until it closes.
    async fn follow(&self, connection: &Connection) {
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut paths = connection.paths_stream();
        let mut selected: Option<PathId> = None;
        let mut seq = 0u64;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    seq += 1;
                    let request = Request { seq, sent: self.clock.now_local() };
                    if let Err(err) = connection.send_datagram(request.encode()) {
                        debug!(%err, "failed to send a clock request");
                    }
                }
                datagram = connection.read_datagram() => {
                    let returned = self.clock.now_local();
                    let Ok(datagram) = datagram else {
                        return;
                    };
                    match Reply::decode(&datagram) {
                        Some(reply) if reply.request.seq <= seq && reply.request.sent <= returned => {
                            self.clock.add(reply.sample(returned));
                            self.answered.send_replace(true);
                        }
                        _ => debug!(len = datagram.len(), "dropped a clock reply"),
                    }
                }
                Some(list) = paths.next() => {
                    let now = list.iter().find(|path| path.is_selected()).map(|path| path.id());
                    if selected.is_some() && now != selected {
                        debug!(?now, "the path to the time reference changed");
                        self.clock.restart();
                    }
                    selected = now;
                }
            }
        }
    }
}
