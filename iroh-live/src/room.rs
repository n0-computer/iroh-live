//! A room member's broadcast as media, followed across its subscriptions.

use std::sync::{Arc, Mutex};

use iroh::EndpointId;
use iroh_live_node::Subscription;
use iroh_live_rooms::Room;
use moq_ext_player::RemoteBroadcast;
use moq_net::broadcast;
use n0_future::{StreamExt, boxed::BoxStream};
use tracing::{Instrument, debug, info_span};

use crate::network::{sealed, signals};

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
/// let player = room
///     .remote_broadcast(peer, "cam")
///     .play(PlayerConfig::default())?;
/// # drop(player);
/// # Ok(())
/// # }
/// ```
pub trait RoomExt: sealed::Sealed {
    /// Returns member `peer`'s broadcast `name`, subscribing again while the member lists it.
    ///
    /// Follows the member through [`Room::subscriptions`]: subscribes once
    /// the member lists `name`, however long that takes, and again after
    /// each end of the subscription while the member still lists it, such
    /// as when the member restarts its broadcast or the session with it
    /// fails. Players switch to each new subscription, and to each new
    /// broadcast within a subscription, such as one over another session.
    /// They adapt to the link that serves the broadcast.
    ///
    /// The broadcast closes once the member stops listing `name` after it
    /// did, the room is left, or the room's last handle drops: the watched
    /// broadcast does not keep the room joined. A member that never lists
    /// `name` leaves the broadcast waiting, so bound the wait if that can
    /// happen. The catalog arrives later: watch [`RemoteBroadcast::catalog`]
    /// for it.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    fn remote_broadcast(&self, peer: EndpointId, name: &str) -> RemoteBroadcast;
}

impl RoomExt for Room {
    fn remote_broadcast(&self, peer: EndpointId, name: &str) -> RemoteBroadcast {
        let serving = Arc::new(Mutex::new(None::<Subscription>));
        let span = info_span!("watch", peer = %peer.fmt_short(), %name);
        let subscriptions = n0_future::stream::unfold(
            self.subscriptions(peer, name),
            |mut subscriptions| async move {
                let subscription = subscriptions.next().await?;
                Some((subscription, subscriptions))
            },
        );
        let feed = Feed {
            subscriptions: Box::pin(subscriptions),
            broadcasts: None,
            serving: Serving(serving.clone()),
        };
        let feed = n0_future::stream::unfold(feed, move |mut feed| {
            async move {
                let broadcast = feed.next().await?;
                Some((broadcast, feed))
            }
            .instrument(span.clone())
        });
        let remote = RemoteBroadcast::from_consumers(feed);
        remote.set_network(signals(move || {
            let serving = serving.lock().expect("poisoned");
            serving.as_ref().and_then(Subscription::serving_link)
        }));
        remote
    }
}

/// The broadcasts of each of a member's subscriptions in turn.
struct Feed {
    subscriptions: BoxStream<Subscription>,
    /// The broadcasts of the subscription that serves now.
    broadcasts: Option<BoxStream<broadcast::Consumer>>,
    serving: Serving,
}

impl Feed {
    /// Returns the next broadcast of the current subscription, or of the next subscription.
    ///
    /// Returns `None` once the subscriptions end, even while the current one
    /// is still open.
    async fn next(&mut self) -> Option<broadcast::Consumer> {
        loop {
            let broadcast = async {
                match self.broadcasts.as_mut() {
                    Some(broadcasts) => broadcasts.next().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                // `MemberSubscriptions` yields the next subscription only once
                // the current one has closed.
                subscription = self.subscriptions.next() => {
                    let Some(subscription) = subscription else {
                        debug!("the member stopped listing the broadcast, or the room was left");
                        return None;
                    };
                    self.broadcasts = Some(Box::pin(subscription.broadcasts()));
                    self.serving.set(Some(subscription));
                }
                broadcast = broadcast => match broadcast {
                    Some(broadcast) => return Some(broadcast),
                    None => self.broadcasts = None,
                },
            }
        }
    }
}

/// The subscription that serves a watched broadcast now, emptied when dropped.
///
/// Dropped with the feed once the subscriptions end, so the last one does
/// not stay open with the remote broadcast.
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
