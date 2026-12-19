//! Following one broadcast of every member, or of one: a task per member, the subscriptions to a member, and the value reader built on both.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    future::Future,
    time::Duration,
};

use iroh::EndpointId;
use iroh_live_node::{Subscription, json::Timed};
use moq_net::broadcast;
use n0_future::{Stream, StreamExt, boxed::BoxStream, task::AbortOnDropHandle};
use n0_watcher::{Direct, Watcher};
use serde::de::DeserializeOwned;
use tokio::{sync::mpsc, time::Instant};
use tracing::{debug, info};

use crate::{Room, RoomState, room::WeakRoom};

/// The first wait before subscribing to a member again, after a subscription that failed or ended early.
const RETRY: Duration = Duration::from_secs(2);

/// The longest wait before subscribing to a member again.
///
/// A subscription that served this long counts as one that worked, and the
/// next starts at once.
const RETRY_MAX: Duration = Duration::from_secs(16);

/// How many member updates wait in [`MemberValues`].
const VALUE_QUEUE: usize = 64;

/// The wait before a member is subscribed to again.
///
/// A member that crashed stays listed until its lease runs out, minutes
/// later, and a broadcast can close as soon as it opens, so the wait doubles
/// with each subscription in a row that fails or ends early, from [`RETRY`]
/// up to [`RETRY_MAX`]. One that served longer resets it.
#[derive(Debug)]
struct Retry {
    wait: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self { wait: RETRY }
    }
}

impl Retry {
    /// Returns the wait after a subscription that served from `since` until now, `None` to subscribe again at once.
    fn served(&mut self, since: Instant) -> Option<Duration> {
        if since.elapsed() >= RETRY_MAX {
            self.wait = RETRY;
            return None;
        }
        Some(self.failed())
    }

    /// Returns the wait after a subscription that failed, and doubles the next one.
    fn failed(&mut self) -> Duration {
        let wait = self.wait;
        self.wait = (self.wait * 2).min(RETRY_MAX);
        wait
    }
}

impl Room {
    /// Runs `task` for every member that publishes `name`, as the membership changes.
    ///
    /// Starts `task(member)` once a member lists `name`, and aborts it once
    /// the member no longer does. A task that ends on its own is started
    /// again only after the member lists `name` anew, so a task that should
    /// outlast a closed broadcast retries itself, for example with
    /// [`subscriptions`](Self::subscriptions). Runs until the room is left,
    /// its last handle drops, or the returned handle drops. It holds no
    /// handle of the room itself, so it does not keep the room joined.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(room: iroh_live_rooms::Room) {
    /// let _readers = room.for_each_member("cam", |member| async move {
    ///     println!("{} publishes a camera", member.fmt_short());
    /// });
    /// # }
    /// ```
    #[must_use = "dropping the handle stops the tasks"]
    pub fn for_each_member<F, Fut>(&self, name: &str, task: F) -> AbortOnDropHandle<()>
    where
        F: FnMut(EndpointId) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let follow = follow(self.watchers(), name.to_owned(), task, |_| async {});
        AbortOnDropHandle::new(tokio::spawn(follow))
    }

    /// Returns the subscriptions to member `peer`'s broadcast `name`, a new one after each end while the member lists it.
    ///
    /// The first [`next`](MemberSubscriptions::next) waits for the member to
    /// list `name`, however long, so bound the wait if it may never do. Each
    /// later one waits for the previous subscription to close, such as when
    /// the member restarts its broadcast or the session with it fails, and
    /// subscribes again. After a subscription that failed, or closed within
    /// sixteen seconds, it waits first, from two seconds up to sixteen, since
    /// a member that vanished stays listed for minutes.
    ///
    /// The subscriptions end once the member stops listing `name` after it
    /// did, the room is left, or its last handle drops. They hold a handle
    /// of the room only while they subscribe, so they do not keep the room
    /// joined.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run(room: iroh_live_rooms::Room, peer: iroh::EndpointId) {
    /// let mut subscriptions = room.subscriptions(peer, "cam");
    /// while let Some(subscription) = subscriptions.next().await {
    ///     let _broadcast = subscription.broadcast();
    ///     // Read the broadcast until it closes, then take the next one.
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn subscriptions(&self, peer: EndpointId, name: &str) -> MemberSubscriptions {
        let (state, left) = self.watchers();
        MemberSubscriptions {
            room: self.downgrade(),
            peer,
            name: name.to_owned(),
            state,
            left,
            retry: Retry::default(),
            listed: false,
            current: None,
        }
    }

    /// Reads track `track` of broadcast `name` from every member that publishes it.
    ///
    /// Members publish such a track with
    /// `room.publish(name)?.build_value(track)`, see
    /// [`PublishBuilder::build_value`]. Each member reports its newest value,
    /// and `None` once it no longer lists `name`.
    /// A member is read through [`subscriptions`](Self::subscriptions), so
    /// one whose subscription ends while it still lists `name`, such as one
    /// whose session failed, is read again. A value that does not decode is
    /// skipped, and a member whose broadcast has no track `track` is not
    /// read until it lists `name` anew. Dropping the returned
    /// [`MemberValues`] stops every reader. The readers do not keep the room
    /// joined.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run(room: iroh_live_rooms::Room) {
    /// let mut presence = room.member_values::<String>("presence", "status");
    /// while let Some(update) = presence.recv().await {
    ///     let member = update.member.fmt_short();
    ///     match update.value {
    ///         Some(status) => println!("{member}: {}", status.value),
    ///         None => println!("{member} left"),
    ///     }
    /// }
    /// # }
    /// ```
    ///
    /// [`PublishBuilder::build_value`]: iroh_live_node::PublishBuilder::build_value
    pub fn member_values<T>(&self, name: &str, track: &str) -> MemberValues<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(VALUE_QUEUE);
        let read = {
            let (room, name, track, tx) = (
                self.downgrade(),
                name.to_owned(),
                track.to_owned(),
                tx.clone(),
            );
            move |member| {
                let subscriptions = room.upgrade().map(|room| room.subscriptions(member, &name));
                read_member(subscriptions, member, track.clone(), tx.clone())
            }
        };
        let stopped = move |member| {
            let tx = tx.clone();
            async move {
                tx.send(MemberValue {
                    member,
                    value: None,
                })
                .await
                .ok();
            }
        };
        let task = tokio::spawn(follow(self.watchers(), name.to_owned(), read, stopped));
        MemberValues {
            rx,
            _follow: AbortOnDropHandle::new(task),
        }
    }

    /// Returns watchers of the room's state and of whether it was left.
    ///
    /// Both end once the room's last handle drops.
    fn watchers(&self) -> (Direct<RoomState>, Direct<bool>) {
        (self.state(), self.inner.done.watch())
    }
}

/// The subscriptions to one member's broadcast, one after another, from [`Room::subscriptions`].
pub struct MemberSubscriptions {
    room: WeakRoom,
    peer: EndpointId,
    name: String,
    state: Direct<RoomState>,
    left: Direct<bool>,
    retry: Retry,
    /// Whether the member listed the name since these subscriptions began.
    listed: bool,
    /// The last subscription handed out, and when it was.
    current: Option<(Subscription, Instant)>,
}

impl fmt::Debug for MemberSubscriptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemberSubscriptions")
            .field("peer", &format_args!("{}", self.peer.fmt_short()))
            .field("name", &self.name)
            .field(
                "current",
                &self.current.as_ref().map(|(current, _)| current),
            )
            .finish_non_exhaustive()
    }
}

impl MemberSubscriptions {
    /// Waits for the previous subscription to close, and returns the next one.
    ///
    /// Returns `None` once the subscriptions end, as
    /// [`Room::subscriptions`] describes. Not cancellation safe: a cancelled
    /// call may drop a subscription it just made, and waits through the
    /// previous one again.
    pub async fn next(&mut self) -> Option<Subscription> {
        if let Some((subscription, since)) = self.current.take() {
            tokio::select! {
                () = subscription.closed() => {}
                () = unlisted(&mut self.state, &mut self.left, self.peer, &self.name) => return None,
            }
            if let Some(wait) = self.retry.served(since) {
                debug!(peer = %self.peer.fmt_short(), name = %self.name, ?wait, "the subscription ended early, waiting");
                if !self.sleep(wait).await {
                    return None;
                }
            }
        }
        loop {
            if !self.until_listed().await {
                return None;
            }
            let room = self.room.upgrade()?;
            let subscribed = tokio::select! {
                subscribed = room.subscribe(self.peer, &self.name) => subscribed,
                () = unlisted(&mut self.state, &mut self.left, self.peer, &self.name) => return None,
            };
            drop(room);
            match subscribed {
                Ok(subscription) => {
                    self.current = Some((subscription.clone(), Instant::now()));
                    return Some(subscription);
                }
                Err(err) => {
                    let wait = self.retry.failed();
                    debug!(peer = %self.peer.fmt_short(), name = %self.name, error = %err, ?wait, "subscribing failed, trying again");
                    if !self.sleep(wait).await {
                        return None;
                    }
                }
            }
        }
    }

    /// Returns the broadcasts of each subscription in turn, each with the subscription it came from.
    ///
    /// Yields every broadcast a subscription moves to, such as one over
    /// another session, then those of the next subscription. Ends once the
    /// subscriptions end, even while the current one is still open.
    pub fn broadcasts(
        self,
    ) -> impl Stream<Item = (Subscription, broadcast::Consumer)> + Send + Unpin + 'static {
        let subscriptions: BoxStream<Subscription> = Box::pin(n0_future::stream::unfold(
            self,
            |mut subscriptions| async move {
                let subscription = subscriptions.next().await?;
                Some((subscription, subscriptions))
            },
        ));
        let current: Option<(Subscription, BoxStream<broadcast::Consumer>)> = None;
        Box::pin(n0_future::stream::unfold(
            (subscriptions, current),
            |(mut subscriptions, mut current)| async move {
                loop {
                    let broadcast = async {
                        match current.as_mut() {
                            Some((_, broadcasts)) => broadcasts.next().await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        // `next` yields the next subscription only once the
                        // current one has closed.
                        subscription = subscriptions.next() => {
                            let subscription = subscription?;
                            let broadcasts = Box::pin(subscription.broadcasts());
                            current = Some((subscription, broadcasts));
                        }
                        broadcast = broadcast => match (broadcast, &current) {
                            (Some(broadcast), Some((subscription, _))) => {
                                let item = (subscription.clone(), broadcast);
                                return Some((item, (subscriptions, current)));
                            }
                            _ => current = None,
                        },
                    }
                }
            },
        ))
    }

    /// Waits until the member lists the name, and returns `false` once the subscriptions end instead.
    async fn until_listed(&mut self) -> bool {
        loop {
            if self.left.get() {
                return false;
            }
            if lists(&self.state.get(), self.peer, &self.name) {
                self.listed = true;
                return true;
            }
            if self.listed {
                return false;
            }
            let changed = tokio::select! {
                changed = self.state.updated() => changed.is_ok(),
                changed = self.left.updated() => changed.is_ok(),
            };
            if !changed {
                return false;
            }
        }
    }

    /// Sleeps for `wait`, and returns `false` if the subscriptions end first.
    async fn sleep(&mut self, wait: Duration) -> bool {
        tokio::select! {
            () = tokio::time::sleep(wait) => true,
            () = unlisted(&mut self.state, &mut self.left, self.peer, &self.name) => false,
        }
    }
}

/// Returns whether `state` lists broadcast `name` of member `peer`.
fn lists(state: &RoomState, peer: EndpointId, name: &str) -> bool {
    state
        .members
        .get(&peer)
        .is_some_and(|member| member.broadcasts.contains(name))
}

/// Waits until member `peer` no longer lists `name`, the room is left, or its last handle drops.
async fn unlisted(
    state: &mut Direct<RoomState>,
    left: &mut Direct<bool>,
    peer: EndpointId,
    name: &str,
) {
    loop {
        if left.get() || !lists(&state.get(), peer, name) {
            return;
        }
        let changed = tokio::select! {
            changed = state.updated() => changed.is_ok(),
            changed = left.updated() => changed.is_ok(),
        };
        if !changed {
            return;
        }
    }
}

/// One update of a member's value, from [`MemberValues`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MemberValue<T> {
    /// The member whose value this is.
    pub member: EndpointId,
    /// The member's newest value, or `None` once it stopped publishing it.
    pub value: Option<Timed<T>>,
}

/// The values of one track across every member, from [`Room::member_values`].
///
/// Dropping it stops every reader.
pub struct MemberValues<T> {
    rx: mpsc::Receiver<MemberValue<T>>,
    _follow: AbortOnDropHandle<()>,
}

impl<T> fmt::Debug for MemberValues<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemberValues")
            .field("queued", &self.rx.len())
            .finish_non_exhaustive()
    }
}

impl<T> MemberValues<T> {
    /// Returns the next member update, if one is waiting.
    pub fn try_recv(&mut self) -> Option<MemberValue<T>> {
        self.rx.try_recv().ok()
    }

    /// Waits for the next member update.
    ///
    /// Returns `None` once the room was left. Cancel safe.
    pub async fn recv(&mut self) -> Option<MemberValue<T>> {
        self.rx.recv().await
    }

    /// Takes every update waiting, and returns each member's newest.
    ///
    /// For a frame loop that applies one state per member and frame: the
    /// older updates of a member that wrote several since the last frame
    /// are dropped. A member that stopped publishing maps to `None`.
    pub fn try_recv_latest(&mut self) -> BTreeMap<EndpointId, Option<Timed<T>>> {
        let mut latest = BTreeMap::new();
        while let Some(update) = self.try_recv() {
            latest.insert(update.member, update.value);
        }
        latest
    }
}

/// Keeps one `start` task per member that lists `name`, until dropped or the room is left.
///
/// Aborts a member's task once the member no longer lists `name`, waits for
/// it to end, and then runs `stopped` for that member, so nothing the task
/// sent arrives after what `stopped` sends.
async fn follow<Fut, Stop>(
    (mut state, mut left): (Direct<RoomState>, Direct<bool>),
    name: String,
    mut start: impl FnMut(EndpointId) -> Fut,
    mut stopped: impl FnMut(EndpointId) -> Stop,
) where
    Fut: Future<Output = ()> + Send + 'static,
    Stop: Future<Output = ()>,
{
    let mut tasks: HashMap<EndpointId, AbortOnDropHandle<()>> = HashMap::new();
    loop {
        if left.get() {
            return;
        }
        let state_now = state.get();
        let gone: Vec<_> = tasks
            .keys()
            .filter(|id| !lists(&state_now, **id, &name))
            .copied()
            .collect();
        for id in gone {
            let task = tasks.remove(&id).expect("listed above");
            task.abort();
            task.await.ok();
            stopped(id).await;
        }
        for id in state_now.members.keys() {
            if lists(&state_now, *id, &name) {
                tasks
                    .entry(*id)
                    .or_insert_with(|| AbortOnDropHandle::new(tokio::spawn(start(*id))));
            }
        }
        let changed = tokio::select! {
            changed = state.updated() => changed.is_ok(),
            changed = left.updated() => changed.is_ok(),
        };
        if !changed {
            return;
        }
    }
}

/// Reads member `member`'s value track into `tx` from each of `subscriptions`, until they end or `tx` closes.
///
/// `None` for `subscriptions` stands for a room whose last handle dropped.
async fn read_member<T: DeserializeOwned>(
    subscriptions: Option<MemberSubscriptions>,
    member: EndpointId,
    track: String,
    tx: mpsc::Sender<MemberValue<T>>,
) {
    let Some(mut subscriptions) = subscriptions else {
        return;
    };
    loop {
        let subscription = tokio::select! {
            subscription = subscriptions.next() => subscription,
            () = tx.closed() => return,
        };
        let Some(subscription) = subscription else {
            return;
        };
        if !read_once(&subscription, member, &track, &tx).await {
            return;
        }
    }
}

/// Reads the value track of `subscription` into `tx` until the subscription closes.
///
/// Skips a value that does not decode. Returns `false` when the member
/// should not be read again: `tx` closed, or the member's broadcast has no
/// such track.
async fn read_once<T: DeserializeOwned>(
    subscription: &Subscription,
    member: EndpointId,
    track: &str,
    tx: &mpsc::Sender<MemberValue<T>>,
) -> bool {
    let peer = member.fmt_short();
    let mut reader = match subscription.value_track::<T>(track) {
        Ok(reader) => reader,
        Err(err) => {
            debug!(%peer, %track, error = %err, "the value track did not open");
            return true;
        }
    };
    loop {
        let value = tokio::select! {
            value = reader.latest() => value,
            () = tx.closed() => return false,
        };
        let err = match value {
            Ok(Some(value)) => {
                let update = MemberValue {
                    member,
                    value: Some(value),
                };
                if tx.send(update).await.is_err() {
                    return false;
                }
                continue;
            }
            Ok(None) => return true,
            Err(err) => err.into_json(),
        };
        match err {
            moq_json::Error::Net(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => {
                info!(%peer, %track, "the member's broadcast has no such value track, not reading it");
                return false;
            }
            moq_json::Error::Net(err) => {
                debug!(%peer, %track, error = %err, "the value track failed");
                return true;
            }
            // The reader moved past the value, and reads on.
            err => debug!(%peer, %track, error = %err, "skipping a value that does not decode"),
        }
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;
    use moq_net::Timestamp;

    use super::*;

    /// Only each member's newest update is kept, including a stop.
    #[tokio::test]
    async fn the_latest_update_per_member_wins() {
        let (tx, rx) = mpsc::channel(8);
        let mut values = MemberValues {
            rx,
            _follow: AbortOnDropHandle::new(tokio::spawn(async {})),
        };
        let (a, b) = (
            SecretKey::from_bytes(&[1; 32]).public(),
            SecretKey::from_bytes(&[2; 32]).public(),
        );
        let at = Timestamp::from(moq_net::clock::Instant::now());
        let updates = [(a, Some(1)), (b, Some(2)), (a, Some(3)), (b, None)];
        for (member, value) in updates {
            let value = value.map(|value| Timed::new(value, at));
            tx.send(MemberValue { member, value }).await.expect("open");
        }
        let latest = values.try_recv_latest();
        let latest: Vec<_> = latest
            .into_iter()
            .map(|(member, value)| (member, value.map(|timed| timed.value)))
            .collect();
        let mut expected = vec![(a, Some(3)), (b, None)];
        expected.sort_by_key(|(member, _)| *member);
        assert_eq!(latest, expected);
        assert!(values.try_recv_latest().is_empty());
    }

    /// Subscriptions that end early wait longer each time, up to the most, and one that served on resets the wait.
    #[tokio::test(start_paused = true)]
    async fn a_subscription_that_ends_early_waits_longer_each_time() {
        let mut retry = Retry::default();
        let waits: Vec<_> = (0..5).map(|_| retry.served(Instant::now())).collect();
        let secs = |secs| Some(Duration::from_secs(secs));
        assert_eq!(waits, [secs(2), secs(4), secs(8), secs(16), secs(16)]);

        let started = Instant::now();
        tokio::time::advance(RETRY_MAX).await;
        assert_eq!(
            retry.served(started),
            None,
            "a subscription that served on subscribes again at once"
        );
        assert_eq!(retry.failed(), RETRY);
        assert_eq!(
            retry.failed(),
            RETRY * 2,
            "a failed subscription waits longer"
        );
    }
}
