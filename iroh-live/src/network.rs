//! A subscription's link, in the media crate's terms.

use std::sync::Mutex;

use iroh_live_node::{LinkId, ServingLink, Subscription};
use moq_ext_player::{NetworkSample, RemoteBroadcast};

/// Reads a [`Subscription`] as media.
///
/// The trait is sealed: only [`Subscription`] implements it.
///
/// # Examples
///
/// ```no_run
/// use iroh_live::{
///     BroadcastTicket, Node,
///     media::{PlayerConfig, SubscriptionExt},
/// };
///
/// # async fn run(node: Node, ticket: BroadcastTicket) -> Result<(), Box<dyn std::error::Error>> {
/// let subscription = node.subscribe_ticket(&ticket).await?;
/// let player = subscription.remote_broadcast().play(PlayerConfig::default())?;
/// # drop(player);
/// # Ok(())
/// # }
/// ```
pub trait SubscriptionExt: sealed::Sealed {
    /// Returns the media of this subscription.
    ///
    /// The broadcast follows the subscription's path through the route table
    /// it was resolved in, so a change of route does not end it, and its
    /// players adapt to the link that serves it. A subscription on one
    /// session re-resolves through that session only. One that
    /// [keeps open](Subscription::keeps_open) reads each broadcast the
    /// subscription moves to, waits through the gaps between them, and
    /// closes with the subscription. It reads the broadcasts the
    /// subscription hands it rather than the route table, so its
    /// `RemoteBroadcast::mux_source` resolves no sibling broadcasts: a
    /// track that a catalog places in another broadcast is not found. The
    /// catalog arrives later: watch
    /// [`RemoteBroadcast::catalog`] for it.
    #[must_use]
    fn remote_broadcast(&self) -> RemoteBroadcast;
}

pub(crate) mod sealed {
    /// Keeps the extension traits to the types implemented here.
    // Sealed: not nameable on purpose.
    #[allow(unnameable_types, reason = "a sealed trait is unnameable on purpose")]
    pub trait Sealed {}

    impl Sealed for iroh_live_node::Subscription {}

    #[cfg(feature = "rooms")]
    impl Sealed for iroh_live_rooms::Room {}
}

impl SubscriptionExt for Subscription {
    fn remote_broadcast(&self) -> RemoteBroadcast {
        let remote = if self.keeps_open() {
            // The subscription waits through gaps, which the route table's
            // patience in `from_resolved` would end.
            RemoteBroadcast::from_consumers(self.broadcasts())
        } else {
            RemoteBroadcast::from_resolved(self.origin(), self.path().clone(), self.broadcast())
        };
        let subscription = self.clone();
        remote.set_network(signals(move || subscription.serving_link()));
        remote
    }
}

/// Returns the network signals of the link `serving` names.
///
/// Each sample reads whichever link serves the broadcast at that moment.
/// The path generation also counts changes of the serving link, so
/// adaptation never compares one link's history with another's.
pub(crate) fn signals(
    serving: impl Fn() -> Option<ServingLink> + Send + Sync + 'static,
) -> impl Fn() -> NetworkSample + Send + Sync + 'static {
    // The serving link and path generation at the last sample, and how often
    // that pair changed.
    let last = Mutex::new((None::<(LinkId, u64)>, 0));
    move || {
        let link = serving();
        let mut last = last.lock().expect("poisoned");
        let serving = link
            .as_ref()
            .map(|link| (link.id, link.sample.path_generation));
        if last.0 != serving {
            *last = (serving, last.1 + 1);
        }
        let mut sample = link.map(|link| link.sample).unwrap_or_default();
        sample.path_generation = last.1;
        sample
    }
}
