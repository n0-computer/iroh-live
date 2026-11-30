//! A room member's broadcast as media, followed across its subscriptions.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use iroh::EndpointId;
use iroh_live_node::Subscription;
use iroh_live_rooms::Room;
use moq_ext_player::RemoteBroadcast;
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info_span};

use crate::network::{sealed, signals};

/// The first wait before subscribing again, after a subscription that failed or ended early.
const RETRY: Duration = Duration::from_secs(2);

/// The longest wait before subscribing again.
///
/// A subscription that served this long counts as one that worked, and the
/// next starts at once.
const RETRY_MAX: Duration = Duration::from_secs(16);

/// Reads a room member's broadcast as media.
///
/// The trait is sealed: only [`Room`] implements it.
///
/// # Examples
///
/// ```no_run
/// use iroh_live::media::{PlayerConfig, RoomExt};
///
/// # fn run(room: iroh_live::rooms::Room, peer: iroh::EndpointId)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// let player = room.watch(peer, "cam").play(PlayerConfig::default())?;
/// # drop(player);
/// # Ok(())
/// # }
/// ```
pub trait RoomExt: sealed::Sealed {
    /// Returns member `peer`'s broadcast `name`, subscribing again while the member lists it.
    ///
    /// Subscribes once the member lists `name`, and again after each end of
    /// the subscription while the member still lists it, such as when the
    /// member restarts its broadcast or the session with it fails. After a
    /// subscription that failed or ended early it waits first, from two
    /// seconds up to sixteen, since a member that vanished stays listed for
    /// minutes. Players switch to each new subscription and adapt to the link
    /// that serves it.
    /// The broadcast closes once the member no longer lists `name`, or the
    /// room is left. The catalog arrives later: watch
    /// [`RemoteBroadcast::catalog`] for it.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    fn watch(&self, peer: EndpointId, name: &str) -> RemoteBroadcast;
}

impl RoomExt for Room {
    fn watch(&self, peer: EndpointId, name: &str) -> RemoteBroadcast {
        let (feed, consumers) = mpsc::channel(1);
        let serving = Arc::new(Mutex::new(None::<Subscription>));
        // Stops the subscriptions once the remote broadcast drops its feed.
        let dropped = CancellationToken::new();
        let consumers = {
            let guard = dropped.clone().drop_guard();
            n0_future::stream::unfold((consumers, guard), |(mut consumers, guard)| async move {
                let next = consumers.recv().await?;
                Some((next, (consumers, guard)))
            })
        };
        // The first listing takes the only sender. Once the member stops
        // listing `name`, its task ends with it, which ends the feed.
        let mut feed = Some(feed);
        let follow = {
            let (room, owned, serving) = (self.clone(), name.to_owned(), serving.clone());
            self.for_each_member(name, move |member| {
                let feed = feed.take_if(|_| member == peer);
                let (room, name, serving) = (room.clone(), owned.clone(), serving.clone());
                async move {
                    if let Some(feed) = feed {
                        subscribe(room, peer, name, feed, serving).await;
                    }
                }
            })
        };
        let span = info_span!("watch", peer = %peer.fmt_short(), %name);
        tokio::spawn(
            async move {
                tokio::select! {
                    () = follow => debug!("the room was left"),
                    () = dropped.cancelled() => {}
                }
            }
            .instrument(span),
        );
        let remote = RemoteBroadcast::from_consumers(consumers);
        remote.set_network(signals(move || {
            let serving = serving.lock().expect("poisoned");
            serving.as_ref().and_then(Subscription::serving_link)
        }));
        remote
    }
}

/// Subscribes to member `peer`'s broadcast `name` and hands each subscription's broadcast to `feed`.
///
/// Subscribes again after each end, until `feed` closes or the task is
/// dropped: at once after a subscription that served for [`RETRY_MAX`], and
/// otherwise after a wait that doubles from [`RETRY`] up to [`RETRY_MAX`],
/// since a member that vanished stays listed for minutes. Holds the current
/// subscription in `serving`, and empties it when it ends, so the last one
/// does not stay open with the remote broadcast.
async fn subscribe(
    room: Room,
    peer: EndpointId,
    name: String,
    feed: mpsc::Sender<moq_net::broadcast::Consumer>,
    serving: Arc<Mutex<Option<Subscription>>>,
) {
    let serving = Serving(serving);
    let mut wait = RETRY;
    loop {
        let started = Instant::now();
        let subscription = tokio::select! {
            subscription = room.subscribe(peer, &name) => subscription,
            () = feed.closed() => return,
        };
        match subscription {
            Ok(subscription) => {
                let broadcast = subscription.broadcast();
                serving.set(Some(subscription.clone()));
                if feed.send(broadcast).await.is_err() {
                    return;
                }
                tokio::select! {
                    () = subscription.closed() => debug!("the subscription ended, subscribing again"),
                    () = feed.closed() => return,
                }
                serving.set(None);
            }
            Err(err) => debug!(error = %err, "subscribing failed, trying again"),
        }
        if started.elapsed() >= RETRY_MAX {
            wait = RETRY;
            continue;
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = feed.closed() => return,
        }
        wait = (wait * 2).min(RETRY_MAX);
    }
}

/// The subscription that serves a watched broadcast now, emptied when dropped.
struct Serving(Arc<Mutex<Option<Subscription>>>);

impl Serving {
    /// Replaces the subscription that serves now.
    fn set(&self, subscription: Option<Subscription>) {
        *self.0.lock().expect("poisoned") = subscription;
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.set(None);
    }
}
