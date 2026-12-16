//! Room chat: a text chat between the members of a room.
//!
//! Each member publishes its messages in a broadcast named [`NAME`] in the
//! room. The broadcast has one `chat` track that holds the member's messages
//! of the last ten seconds as JSON, in the format `@moq/room` reads too.
//!
//! [`Chat`] is the whole chat in one handle. It publishes this member's
//! messages, reads every other member's, and returns them from
//! [`Chat::try_recv`] or [`Chat::recv`]. [`Chat::split`] parts it into the
//! sending half, a [`Publication`] of a [`Writer`], and the receiving half,
//! [`Messages`], for an application that sends from one place and receives
//! in another.

use std::{collections::VecDeque, time::Duration};

use iroh::EndpointId;
use iroh_live_node::Publication;
use moq_json::window;
use moq_net::{
    broadcast::{self, TracksEvent},
    track,
};
use n0_error::{Result, StdResultExt};
use n0_future::{StreamExt, task::AbortOnDropHandle};
use tokio::{sync::mpsc, time::Instant};
use tracing::{debug, warn};

use crate::{MemberSubscriptions, Room};

/// The name of the track that carries the chat window.
const TRACK: &str = "chat";

/// The chat track's delivery priority, below audio and video.
const PRIORITY: i8 = 10;

/// How long a sent message stays in the window.
const HISTORY: Duration = Duration::from_secs(10);

/// A message entering, leaving or missed from the window.
type Event = window::Event<String>;

/// The name of the chat broadcast.
pub const NAME: &str = "chat";

/// How many typed messages wait for the writer task.
const SEND_QUEUE: usize = 16;

/// How many received messages wait for the application in [`Messages`].
const RECV_QUEUE: usize = 64;

/// How many delivered messages a reader remembers to skip replays.
const REMEMBERED: usize = 64;

/// The pause before a reader lists the tracks of a member's open chat broadcast again.
const RELIST_PAUSE: Duration = Duration::from_secs(1);

/// A message another member sent.
#[derive(Debug, Clone)]
pub struct Message {
    /// The member that sent it.
    pub from: EndpointId,
    /// The message text.
    pub text: String,
}

/// This member's chat in a room, and every other member's.
///
/// Dropping it withdraws this member's chat and stops the readers. Neither
/// keeps the room joined: the readers stop once its last handle drops.
#[derive(Debug)]
pub struct Chat {
    publication: Publication<Writer>,
    messages: Messages,
}

impl Chat {
    /// Publishes this member's chat into `room` and starts reading the others.
    ///
    /// Keeps one reader per member that publishes [`NAME`], as the
    /// membership changes. A reader follows the member through
    /// [`Room::subscriptions`], and a new subscription replays the member's
    /// window without repeating the messages delivered already.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Left`](crate::Error::Left) once the room was left,
    /// and if the chat broadcast cannot be published.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn new(room: &Room) -> Result<Self> {
        let publication: Publication<Writer> = room.publish(NAME)?.build()?;
        let (tx, rx) = mpsc::channel(RECV_QUEUE);
        let weak = room.downgrade();
        let follow = room.for_each_member(NAME, move |from| {
            let subscriptions = weak.upgrade().map(|room| room.subscriptions(from, NAME));
            read(subscriptions, from, tx.clone())
        });
        Ok(Self {
            publication,
            messages: Messages {
                rx,
                _follow: follow,
            },
        })
    }

    /// Sends `text` to the room, or drops it if sixteen messages wait to be written already.
    ///
    /// [`recv`](Self::recv) returns only the other members' messages, never
    /// this member's own.
    pub fn send(&self, text: impl Into<String>) {
        self.publication.broadcast().send(text);
    }

    /// Returns the next received message, if one is waiting.
    pub fn try_recv(&mut self) -> Option<Message> {
        self.messages.try_recv()
    }

    /// Waits for the next received message.
    ///
    /// Returns `None` once the room was left. Cancel safe.
    pub async fn recv(&mut self) -> Option<Message> {
        self.messages.recv().await
    }

    /// Parts the chat into this member's chat publication and the received messages.
    ///
    /// Send with `publication.broadcast().send(text)`. Dropping the
    /// publication withdraws this member's chat, and dropping the messages
    /// stops the readers.
    pub fn split(self) -> (Publication<Writer>, Messages) {
        (self.publication, self.messages)
    }
}

/// The messages other members send, from [`Chat::split`].
///
/// Dropping it stops the readers.
#[derive(Debug)]
pub struct Messages {
    rx: mpsc::Receiver<Message>,
    _follow: AbortOnDropHandle<()>,
}

impl Messages {
    /// Returns the next received message, if one is waiting.
    pub fn try_recv(&mut self) -> Option<Message> {
        self.rx.try_recv().ok()
    }

    /// Waits for the next received message.
    ///
    /// Returns `None` once the room was left. Cancel safe.
    pub async fn recv(&mut self) -> Option<Message> {
        self.rx.recv().await
    }
}

/// This member's chat broadcast, and the task that writes messages into it and expires them.
///
/// Build it with `room.publish(NAME)?.build::<Writer>()`, which creates the
/// track before the other members can see the broadcast, or take it from
/// [`Chat::split`].
#[derive(Debug)]
pub struct Writer {
    tx: mpsc::Sender<String>,
    _task: AbortOnDropHandle<()>,
}

/// A broadcast that closes when dropped.
struct ClosesOnDrop(broadcast::Producer);

impl Drop for ClosesOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Writer {
    /// Sends `text` to the room, or drops it if sixteen messages wait to be written already.
    pub fn send(&self, text: impl Into<String>) {
        if self.tx.try_send(text.into()).is_err() {
            warn!("the chat writer is backed up, dropping a message");
        }
    }
}

impl TryFrom<broadcast::Producer> for Writer {
    type Error = moq_net::Error;

    /// Creates the chat track on `producer` and starts writing it.
    ///
    /// [`PublishBuilder::build`](iroh_live_node::PublishBuilder::build)
    /// builds a writer this way before the other members can see the
    /// broadcast, so no member finds the broadcast without its track.
    ///
    /// # Errors
    ///
    /// Fails with [`moq_net::Error::Duplicate`] if `producer` has a chat
    /// track already.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    fn try_from(mut producer: broadcast::Producer) -> Result<Self, Self::Error> {
        let mut publisher = Publisher::create(&mut producer)?;
        let (tx, mut rx) = mpsc::channel::<String>(SEND_QUEUE);
        let task = tokio::spawn(async move {
            // Closed when the task ends, which withdraws the chat from the
            // room: the room holds the broadcast open otherwise.
            let _producer = ClosesOnDrop(producer);
            loop {
                let text = tokio::select! {
                    text = rx.recv() => text,
                    () = publisher.expiry() => match publisher.prune() {
                        Ok(()) => continue,
                        Err(err) => {
                            warn!(error = %err, "the chat window failed");
                            return;
                        }
                    },
                };
                let Some(text) = text else { return };
                if let Err(err) = publisher.send(&text) {
                    warn!(error = %err, "failed to send the chat message");
                }
            }
        });
        Ok(Self {
            tx,
            _task: AbortOnDropHandle::new(task),
        })
    }
}

/// Reads member `from`'s chat into `tx` from each of `subscriptions`, until they end or `tx` closes.
///
/// A new subscription replays the member's window, and messages delivered
/// already are skipped. `None` for `subscriptions` stands for a room whose
/// last handle dropped.
async fn read(
    subscriptions: Option<MemberSubscriptions>,
    from: EndpointId,
    tx: mpsc::Sender<Message>,
) {
    let Some(mut subscriptions) = subscriptions else {
        return;
    };
    let mut delivered = VecDeque::new();
    loop {
        let subscription = tokio::select! {
            subscription = subscriptions.next() => subscription,
            () = tx.closed() => return,
        };
        let Some(subscription) = subscription else {
            return;
        };
        let mut broadcasts = subscription.broadcasts();
        // The subscription moves to a new broadcast on another session, or
        // when the member restarts it.
        while let Some(broadcast) = tokio::select! {
            broadcast = broadcasts.next() => broadcast,
            () = tx.closed() => return,
        } {
            if let Err(err) = read_broadcast(&broadcast, from, &mut delivered, &tx).await {
                debug!(peer = %from.fmt_short(), error = %err, "chat read ended");
            }
            if tx.is_closed() {
                return;
            }
        }
    }
}

/// Reads member `from`'s chat track each time `broadcast` lists it, until the broadcast or `tx` closes.
///
/// A member that restarts its chat over the same session keeps the broadcast
/// open, but ends the track listing that reported the old chat track. So
/// after a listing that found a chat track ends, this lists the tracks again.
/// After a listing that found none, this returns, and the caller reads the
/// next broadcast the subscription moves to.
async fn read_broadcast(
    broadcast: &broadcast::Consumer,
    from: EndpointId,
    delivered: &mut VecDeque<(u64, String)>,
    tx: &mpsc::Sender<Message>,
) -> Result<()> {
    loop {
        let mut tracks = broadcast
            .tracks()
            .std_context("listing the chat broadcast")?;
        let mut read = false;
        loop {
            let event = tokio::select! {
                event = tracks.next() => event,
                () = tx.closed() => return Ok(()),
            };
            match event {
                Ok(Some(TracksEvent::Added { name, .. })) if &*name == TRACK => {
                    read = true;
                    // Whether the track ends cleanly or not, the listing
                    // reports the next chat track.
                    if let Err(err) = read_once(broadcast, from, delivered, tx).await {
                        debug!(peer = %from.fmt_short(), error = %err, "chat track ended");
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                // A peer that cannot list its tracks serves the chat once, if at all.
                Err(moq_net::Error::Stream(moq_net::StreamError::NotSupported)) => {
                    return read_once(broadcast, from, delivered, tx).await;
                }
                Err(err) => return Err(err).std_context("listing the chat broadcast"),
            }
        }
        if !read || broadcast.is_closed() {
            return Ok(());
        }
        debug!(peer = %from.fmt_short(), "chat listing ended on an open broadcast, listing again");
        // A peer that ends each listing at once must not keep this in a tight loop.
        tokio::select! {
            () = tokio::time::sleep(RELIST_PAUSE) => {}
            _ = broadcast.closed() => return Ok(()),
            () = tx.closed() => return Ok(()),
        }
    }
}

/// Reads member `from`'s chat track from `broadcast` until the track or the broadcast ends, or `tx` closes.
async fn read_once(
    broadcast: &broadcast::Consumer,
    from: EndpointId,
    delivered: &mut VecDeque<(u64, String)>,
    tx: &mpsc::Sender<Message>,
) -> Result<()> {
    let mut chat = subscribe(broadcast).await?;
    loop {
        // A broadcast whose session died does not always end its tracks.
        let event = tokio::select! {
            event = chat.next() => event.std_context("reading the chat")?,
            _ = broadcast.closed() => None,
            () = tx.closed() => None,
        };
        let Some(event) = event else {
            return Ok(());
        };
        let Event::Push { index, value } = event.value else {
            continue;
        };
        let Some(text) = remember(delivered, index, value) else {
            continue;
        };
        if tx.send(Message { from, text }).await.is_err() {
            return Ok(());
        }
    }
}

/// The writer of this member's chat window.
///
/// It retires each message once the window's history has passed.
struct Publisher {
    producer: window::Producer<String>,
    /// When each message in the window expires, oldest first.
    expires: VecDeque<Instant>,
}

impl Publisher {
    /// Creates the chat track on `broadcast`, failing if it has one already.
    fn create(broadcast: &mut broadcast::Producer) -> Result<Self, moq_net::Error> {
        let info = track::Info::default()
            .with_timescale(moq_net::Timescale::MILLI)
            .with_priority(PRIORITY);
        let track = broadcast
            .create_track(TRACK, info)
            .ok_or(moq_net::Error::Duplicate)?;
        let config = window::Config::default().with_ops(false);
        Ok(Self {
            producer: window::Producer::new(track, config),
            expires: VecDeque::new(),
        })
    }

    /// Appends `text` to the window, retiring expired messages first.
    fn send(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.prune()?;
        let text = text.to_owned();
        self.producer
            .push(&text, track_time())
            .std_context("writing the chat window")?;
        self.expires.push_back(Instant::now() + HISTORY);
        Ok(())
    }

    /// Waits until the oldest message expires, or forever with none.
    async fn expiry(&self) {
        match self.expires.front() {
            Some(at) => tokio::time::sleep_until(*at).await,
            None => std::future::pending().await,
        }
    }

    /// Retires the messages whose history has passed.
    fn prune(&mut self) -> Result<()> {
        let now = Instant::now();
        let count = self.expires.iter().take_while(|at| **at <= now).count();
        if count == 0 {
            return Ok(());
        }
        self.producer
            .pop(count as u64, track_time())
            .std_context("retiring chat messages")?;
        self.expires.drain(..count);
        Ok(())
    }
}

/// The reader of a member's chat window, from its newest group.
enum Subscriber {
    /// Waiting for the track's newest group, which holds the whole window.
    Positioning(Option<Box<track::Subscriber>>),
    /// Reading the window from that group on.
    Reading(Box<window::Consumer<String>>),
}

impl Subscriber {
    /// Returns the next window event, or `None` once the track ends.
    ///
    /// Cancel safe: a cancelled read keeps its position.
    async fn next(&mut self) -> moq_json::Result<Option<moq_json::Timed<Event>>> {
        if let Self::Positioning(pending) = self {
            let track = pending.as_mut().expect("positioning holds the track");
            // Older groups only replay what the newest holds.
            let largest = track.largest().await;
            let mut track = *pending.take().expect("positioning holds the track");
            if let Some(largest) = largest {
                track = track.with_range(largest.group..);
            }
            *self = Self::Reading(Box::new(window::Consumer::new(track, Default::default())));
        }
        let Self::Reading(consumer) = self else {
            unreachable!("positioned above");
        };
        consumer.next().await
    }
}

/// Returns the current time on the chat track's millisecond scale.
fn track_time() -> moq_net::Timestamp {
    moq_net::Timestamp::from(moq_net::clock::Instant::now())
}

/// Subscribes to the chat window of `broadcast`.
async fn subscribe(broadcast: &broadcast::Consumer) -> Result<Subscriber> {
    let track = broadcast
        .track(TRACK)
        .std_context("subscribing to the chat")?;
    let subscriber = track
        .subscribe(None)
        .await
        .std_context("subscribing to the chat")?;
    Ok(Subscriber::Positioning(Some(Box::new(subscriber))))
}

/// Returns the message at `index` once, remembering that it was delivered.
///
/// Keyed by index and text: a member that restarted counts from zero again,
/// with new text.
fn remember(delivered: &mut VecDeque<(u64, String)>, index: u64, text: String) -> Option<String> {
    let seen = (index, text);
    if delivered.contains(&seen) {
        return None;
    }
    let text = seen.1.clone();
    delivered.push_back(seen);
    if delivered.len() > REMEMBERED {
        delivered.pop_front();
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer creates its track as it is built, so a second one on the same broadcast is refused.
    #[tokio::test]
    async fn a_writer_creates_its_track_as_it_is_built() {
        let producer = broadcast::Info::new().produce();
        let _writer = Writer::try_from(producer.clone()).expect("writer");
        assert!(matches!(
            Writer::try_from(producer.clone()),
            Err(moq_net::Error::Duplicate)
        ));
    }

    /// A message the writer sends reaches a subscriber of its broadcast.
    #[tokio::test]
    async fn a_message_reaches_a_subscriber() {
        let producer = broadcast::Info::new().produce();
        let writer = Writer::try_from(producer.clone()).expect("writer");
        let mut chat = subscribe(&producer.consume()).await.expect("subscribe");
        writer.send("hello");
        let event = tokio::time::timeout(Duration::from_secs(5), chat.next())
            .await
            .expect("timed out")
            .expect("read")
            .expect("an event");
        assert!(matches!(event.value, Event::Push { value, .. } if value == "hello"));
    }

    /// A replayed window is skipped, and a restarted member is heard.
    #[test]
    fn a_replay_is_skipped_and_a_restart_is_not() {
        let mut delivered = VecDeque::new();
        assert!(remember(&mut delivered, 0, "a".into()).is_some());
        assert!(remember(&mut delivered, 1, "b".into()).is_some());
        assert!(
            remember(&mut delivered, 1, "b".into()).is_none(),
            "a replay"
        );
        assert!(
            remember(&mut delivered, 0, "again".into()).is_some(),
            "a restart"
        );
    }
}
