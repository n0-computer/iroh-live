//! Following one broadcast of every member: a task per member, and the value reader built on it.

use std::{collections::HashMap, fmt, future::Future, time::Duration};

use iroh::EndpointId;
use iroh_live_node::json::Timed;
use n0_error::{Result, StdResultExt};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::Watcher;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tracing::debug;

use crate::Room;

/// How long a reader waits before it reads a member again.
pub(crate) const RETRY: Duration = Duration::from_secs(2);

/// How many member updates wait in [`MemberValues`].
const VALUE_QUEUE: usize = 64;

impl Room {
    /// Runs `task` for every member that publishes `name`, as the membership changes.
    ///
    /// Starts `task(member)` once a member lists `name`, and aborts it once
    /// the member no longer does. A task that ends on its own is started
    /// again only after the member lists `name` anew, so a task that should
    /// outlast a closed broadcast retries itself. The returned future runs
    /// until the room is left or the future is dropped: spawn it and hold the
    /// handle.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn run(room: iroh_live_rooms::Room) {
    /// use n0_future::task::AbortOnDropHandle;
    ///
    /// let readers = room.for_each_member("cam", |member| async move {
    ///     println!("{} publishes a camera", member.fmt_short());
    /// });
    /// let _readers = AbortOnDropHandle::new(tokio::spawn(readers));
    /// # }
    /// ```
    pub fn for_each_member<F, Fut>(
        &self,
        name: &str,
        task: F,
    ) -> impl Future<Output = ()> + Send + 'static
    where
        F: FnMut(EndpointId) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        follow(self.clone(), name.to_owned(), task, |_| async {})
    }

    /// Reads track `track` of broadcast `name` from every member that publishes it.
    ///
    /// The counterpart of [`publish_value`](Self::publish_value): each member
    /// reports its newest value, and `None` once it no longer lists `name`.
    /// A member whose read ends while it still lists `name`, such as one
    /// that restarted, is read again after two seconds. Dropping the returned
    /// [`MemberValues`] stops every reader.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run(room: iroh_live_rooms::Room) {
    /// let mut presence = room.read_values::<String>("presence", "status");
    /// while let Some((member, status)) = presence.recv().await {
    ///     match status {
    ///         Some(status) => println!("{}: {}", member.fmt_short(), status.value),
    ///         None => println!("{} left", member.fmt_short()),
    ///     }
    /// }
    /// # }
    /// ```
    pub fn read_values<T>(&self, name: &str, track: &str) -> MemberValues<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(VALUE_QUEUE);
        let read = {
            let (room, name, track, tx) =
                (self.clone(), name.to_owned(), track.to_owned(), tx.clone());
            move |member| {
                read_member(
                    room.clone(),
                    member,
                    name.clone(),
                    track.clone(),
                    tx.clone(),
                )
            }
        };
        let stopped = move |member| {
            let tx = tx.clone();
            async move {
                tx.send((member, None)).await.ok();
            }
        };
        let task = tokio::spawn(follow(self.clone(), name.to_owned(), read, stopped));
        MemberValues {
            rx,
            _follow: AbortOnDropHandle::new(task),
        }
    }
}

/// One update of a member's value: the newest value, or `None` once the member stopped publishing it.
type Update<T> = (EndpointId, Option<Timed<T>>);

/// The values of one track across every member, from [`Room::read_values`].
///
/// Dropping it stops every reader.
pub struct MemberValues<T> {
    rx: mpsc::Receiver<Update<T>>,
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
    ///
    /// The value is `None` for a member that stopped publishing the track.
    pub fn try_recv(&mut self) -> Option<(EndpointId, Option<Timed<T>>)> {
        self.rx.try_recv().ok()
    }

    /// Waits for the next member update.
    ///
    /// The value is `None` for a member that stopped publishing the track.
    /// Returns `None` once the room was left. Cancel safe.
    pub async fn recv(&mut self) -> Option<(EndpointId, Option<Timed<T>>)> {
        self.rx.recv().await
    }
}

/// Keeps one `start` task per member that lists `name`, until dropped or the room is left.
///
/// Aborts a member's task once the member no longer lists `name`, waits for
/// it to end, and then runs `stopped` for that member, so nothing the task
/// sent arrives after what `stopped` sends.
async fn follow<Fut, Stop>(
    room: Room,
    name: String,
    mut start: impl FnMut(EndpointId) -> Fut,
    mut stopped: impl FnMut(EndpointId) -> Stop,
) where
    Fut: Future<Output = ()> + Send + 'static,
    Stop: Future<Output = ()>,
{
    let mut state = room.state();
    let mut left = room.inner.done.watch();
    let mut tasks: HashMap<EndpointId, AbortOnDropHandle<()>> = HashMap::new();
    loop {
        if left.get() {
            return;
        }
        let members = state.get().members;
        let lists = |id: &EndpointId| {
            members
                .get(id)
                .is_some_and(|member| member.broadcasts.contains(&name))
        };
        let gone: Vec<_> = tasks.keys().filter(|id| !lists(id)).copied().collect();
        for id in gone {
            let task = tasks.remove(&id).expect("listed above");
            task.abort();
            task.await.ok();
            stopped(id).await;
        }
        for id in members.keys().filter(|id| lists(id)) {
            tasks
                .entry(*id)
                .or_insert_with(|| AbortOnDropHandle::new(tokio::spawn(start(*id))));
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

/// Reads member `member`'s value track into `tx`, again after each end, until `tx` closes.
async fn read_member<T: DeserializeOwned>(
    room: Room,
    member: EndpointId,
    name: String,
    track: String,
    tx: mpsc::Sender<Update<T>>,
) {
    while !tx.is_closed() {
        if let Err(err) = read_once(&room, member, &name, &track, &tx).await {
            debug!(peer = %member.fmt_short(), %name, %track, error = %err, "a value read ended");
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// Reads member `member`'s value track into `tx` until its subscription closes.
async fn read_once<T: DeserializeOwned>(
    room: &Room,
    member: EndpointId,
    name: &str,
    track: &str,
    tx: &mpsc::Sender<Update<T>>,
) -> Result<()> {
    let subscription = room.subscribe(member, name).await?;
    let mut reader = subscription.value_track::<T>(track)?;
    while let Some(value) = reader.latest().await.std_context("reading the value")? {
        if tx.send((member, Some(value))).await.is_err() {
            break;
        }
    }
    Ok(())
}
