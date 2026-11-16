//! A room member's broadcast as media, followed across its subscriptions,
//! and this member's broadcast published with the node's allocator.

#[cfg(feature = "player")]
use std::sync::{Arc, Mutex};

#[cfg(feature = "player")]
use iroh::EndpointId;
#[cfg(feature = "player")]
use iroh_live_node::Subscription;
use iroh_live_rooms::Room;
#[cfg(feature = "player")]
use moq_ext_player::RemoteBroadcast;
#[cfg(feature = "publisher")]
use moq_ext_publisher::LocalBroadcast;
#[cfg(feature = "player")]
use tracing::{Instrument, debug, info_span};

#[cfg(feature = "player")]
use crate::network::signals;

/// Reads a room member's broadcast as media, and publishes this member's.
///
/// The trait is sealed: only [`Room`] implements it. `watch` needs the
/// `player` feature, `publish_media` the `publisher` feature.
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
    /// Follows the member through [`Room::subscriptions`]: subscribes once
    /// the member lists `name`, however long that takes, and again after
    /// each end of the subscription while the member still lists it, such
    /// as when the member restarts its broadcast or the session with it
    /// fails. Players switch to each new subscription and adapt to the link
    /// that serves it.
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
    #[cfg(feature = "player")]
    #[must_use]
    fn watch(&self, peer: EndpointId, name: &str) -> RemoteBroadcast;

    /// Publishes a [`LocalBroadcast`] into the room as `name`, to its members only, and returns it.
    ///
    /// On a node with [`rate_control`](iroh_live_node::NodeConfig::rate_control),
    /// the broadcast's encoders follow
    /// [`Node::bandwidth`](iroh_live_node::Node::bandwidth). Otherwise this
    /// is [`Room::publish`], which stays for a bare producer.
    ///
    /// # Errors
    ///
    /// Fails like [`Room::publish`].
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[cfg(feature = "publisher")]
    fn publish_media(&self, name: &str) -> Result<LocalBroadcast, iroh_live_rooms::Error>;
}

impl RoomExt for Room {
    #[cfg(feature = "publisher")]
    fn publish_media(&self, name: &str) -> Result<LocalBroadcast, iroh_live_rooms::Error> {
        let broadcast: LocalBroadcast = self.publish(name)?;
        crate::publish::follow_rate(self.node(), &broadcast);
        Ok(broadcast)
    }

    #[cfg(feature = "player")]
    fn watch(&self, peer: EndpointId, name: &str) -> RemoteBroadcast {
        let serving = Arc::new(Mutex::new(None::<Subscription>));
        let span = info_span!("watch", peer = %peer.fmt_short(), %name);
        let feed = {
            let state = (self.subscriptions(peer, name), Serving(serving.clone()));
            n0_future::stream::unfold(state, move |(mut subscriptions, serving)| {
                async move {
                    let Some(subscription) = subscriptions.next().await else {
                        debug!("the member stopped listing the broadcast, or the room was left");
                        return None;
                    };
                    let broadcast = subscription.broadcast();
                    serving.set(Some(subscription));
                    Some((broadcast, (subscriptions, serving)))
                }
                .instrument(span.clone())
            })
        };
        let remote = RemoteBroadcast::from_consumers(feed);
        remote.set_network(signals(move || {
            let serving = serving.lock().expect("poisoned");
            serving.as_ref().and_then(Subscription::serving_link)
        }));
        remote
    }
}

/// The subscription that serves a watched broadcast now, emptied when dropped.
///
/// Dropped with the feed once the subscriptions end, so the last one does
/// not stay open with the remote broadcast.
#[cfg(feature = "player")]
struct Serving(Arc<Mutex<Option<Subscription>>>);

#[cfg(feature = "player")]
impl Serving {
    /// Replaces the subscription that serves now.
    fn set(&self, subscription: Option<Subscription>) {
        *self.0.lock().expect("poisoned") = subscription;
    }
}

#[cfg(feature = "player")]
impl Drop for Serving {
    fn drop(&mut self) {
        self.set(None);
    }
}

mod sealed {
    /// Keeps [`RoomExt`](super::RoomExt) to the type implemented here.
    #[allow(unnameable_types, reason = "a sealed trait is unnameable on purpose")]
    pub trait Sealed {}

    impl Sealed for iroh_live_rooms::Room {}
}
